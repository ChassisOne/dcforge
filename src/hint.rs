//! What to do about common errors, shown on stderr after upstream's message.

use crate::error::Error;
use crate::paths;

/// How the program was called, for commands in messages.
pub fn program() -> &'static str {
    let path = std::env::args().next().unwrap_or_default();
    if paths::basename(&path) == crate::NAME {
        crate::NAME
    } else {
        "devcontainer"
    }
}

/// Whether the shell would find the program.
fn is_installed(program: &str) -> bool {
    if program.contains('/') {
        return std::path::Path::new(program).is_file();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|folder| folder.join(program).is_file())
}

fn missing_program(program: &str) -> Option<String> {
    let hint = match paths::basename(program) {
        "docker-compose" => "Docker Compose was not found. Install Docker's Compose plugin, or give the path of docker-compose with --docker-compose-path.",
        "docker" => "Docker was not found. Install its command line program or give its path with --docker-path. For Podman use --docker-path podman.",
        "podman" => "Podman was not found. Install it, or give its path with --docker-path.",
        _ => return Some(format!("'{program}' was not found. Is it installed and in the PATH?")),
    };
    Some(hint.into())
}

pub fn hint(e: &Error) -> Option<String> {
    let name = program();
    let spawned = e.message.strip_prefix("spawn ");
    if let Some(program) = spawned.and_then(|m| m.strip_suffix(" ENOENT")) {
        return if is_installed(program) {
            Some("The folder to start it in does not exist. Check --workspace-folder.".into())
        } else {
            missing_program(program)
        };
    }
    if e.output.contains("no space left on device") {
        return Some(
            "The disk is full. 'docker system df' shows how much of it Docker uses.".into(),
        );
    }
    // Commands in the container and in Dockerfiles can fail for the same reasons as ours.
    let is_ours =
        !e.message.starts_with("Command failed: /bin/sh") && !e.message.contains(" build ");
    let output = if is_ours { e.output.as_str() } else { "" };
    let text = format!("{}\n{output}", e.message).to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| text.contains(p));
    let hint = if has(&[
        "permission denied while trying to connect",
        "docker.sock: connect: permission denied",
    ]) {
        "Your user may not use Docker's socket. Add it to the 'docker' group and log in again, or use rootless Docker or Podman.".into()
    } else if has(&[
        "cannot connect to the docker daemon",
        "failed to connect to the docker api",
        "error during connect",
        "docker daemon is not running",
    ]) {
        "Is Docker running? Start it, and check it with 'docker info'. DOCKER_HOST and 'docker context' select which one is used.".into()
    } else if has(&["cannot connect to podman", "unable to connect to podman"]) {
        "Is Podman's machine or service running? Start it, for example with 'podman machine start'."
            .into()
    } else if e.message.starts_with("Cannot listen on port") {
        if has(&["permission denied"]) {
            format!("Ports below 1024 can need more permissions. Use another local port: '{name} port-forward 8080:80'.")
        } else {
            format!("Use another local port, for example '{name} port-forward 13000:3000'.")
        }
    } else if has(&[
        "port is already allocated",
        "address already in use",
        "ports are not available",
    ]) {
        format!("Something else uses this port of the host. Stop it, or change the port in appPort, runArgs or the Compose file. '{name} port-forward' reaches ports without publishing them, and takes another one if necessary.")
    } else if has(&["bind source path does not exist"]) {
        "Docker can't see this folder. If it runs in a virtual machine, as on macOS, the folder is not shared with it. By default, colima only shares your home folder; /tmp is /private/tmp.".into()
    } else if e.message == "Dev container not found." {
        format!("Create it with '{name} up', with the same --workspace-folder, --config or --id-label. 'docker ps -a' shows all containers.")
    } else if has(&["no such container"]) || has(&["container"]) && has(&["is not running"]) {
        format!("The container was stopped or removed. '{name} up' starts or creates it.")
    } else if e.message.starts_with("Shell server terminated") {
        format!("Is the container running? '{name} up' starts it.")
    } else if e.message.starts_with("Dev container config (") && e.message.ends_with("not found.") {
        format!("Check --workspace-folder, or give the file with --config. To create one: '{name} templates apply --template-id ghcr.io/devcontainers/templates/debian'.")
    } else if e.message.starts_with("Request to ") {
        if has(&["certificate", "unknownissuer"]) {
            "If a proxy replaces certificates, put its CA certificate in a file and set NODE_EXTRA_CA_CERTS to its path.".into()
        } else {
            "Check the network connection. Proxies are taken from HTTPS_PROXY and NO_PROXY.".into()
        }
    } else if e
        .message
        .contains("You may not have permission to access this Feature")
    {
        "Check the spelling of its ID and version. If it is private, log in with 'docker login <registry>'.".into()
    } else {
        return None;
    };
    Some(hint)
}

/// The most similar of the names, if one is similar enough for a typing mistake.
pub fn closest<'a>(name: &str, names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let limit = (name.chars().count() / 3).min(3);
    names
        .map(|n| (distance(name, n), n))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n)
}

/// The number of changed, added, removed or swapped characters.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut rows = vec![(0..=b.len()).collect::<Vec<_>>()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let changed = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j - 1] + changed)
                .min(rows[i - 1][j] + 1)
                .min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            row.push(best);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(message: &str, output: &str) -> String {
        let e = Error {
            output: output.into(),
            ..Error::new(message)
        };
        hint(&e).unwrap_or_default()
    }

    #[test]
    fn hints() {
        let failed = "Command failed: docker ps";
        for (message, output, expected) in [
            ("spawn /none/docker ENOENT", "", "Docker was not found"),
            ("spawn /none/podman ENOENT", "", "Podman was not found"),
            ("spawn /none/docker-compose ENOENT", "", "Compose was not found"),
            ("spawn /bin/sh ENOENT", "", "folder to start it in"),
            (failed, "Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?", "Is Docker running?"),
            (failed, "failed to connect to the docker API at unix:///x", "Is Docker running?"),
            (failed, "permission denied while trying to connect to the Docker daemon socket at unix:///x", "'docker' group"),
            ("Command failed: docker run -p 80:80 --entrypoint /bin/sh x", "Bind for 0.0.0.0:80 failed: port is already allocated", "appPort"),
            (failed, "Error response from daemon: No such container: x", "stopped or removed"),
            (failed, "Error response from daemon: container x is not running", "stopped or removed"),
            (failed, "invalid mount config for type \"bind\": bind source path does not exist: /x", "virtual machine"),
            (failed, "write /x: no space left on device", "disk is full"),
            ("Cannot listen on port 3000: Address already in use (os error 48)", "", "port-forward 13000"),
            ("Dev container not found.", "", " up'"),
            ("Dev container is not running.", "", "stopped or removed"),
            ("Shell server terminated (exit status: 1)", "", "running?"),
            ("Dev container config (/x) not found.", "", "templates apply"),
            ("Request to ghcr.io failed: io: Connection refused", "", "network"),
            ("Request to ghcr.io failed: invalid peer certificate: UnknownIssuer", "", "NODE_EXTRA_CA_CERTS"),
        ] {
            let hint = of(message, output);
            assert!(hint.contains(expected), "{message} {output}: {hint}");
        }
        assert_eq!(of(failed, "something else"), "");
        let output = "Cannot connect to the Docker daemon";
        assert_eq!(of("Command failed: /bin/sh -c docker ps", output), "");
    }

    #[test]
    fn similar_names() {
        let names = ["up", "workspace-folder", "stop", "exec"];
        let closest = |name| closest(name, names.into_iter());
        assert_eq!(closest("workspace-foldr"), Some("workspace-folder"));
        assert_eq!(closest("sotp"), Some("stop"));
        assert_eq!(closest("upp"), Some("up"));
        assert_eq!(closest("xx"), None);
        assert_eq!(closest("docker"), None);
    }

    #[test]
    fn hint_for_unshared_mount() {
        let error = Error {
            output:
                "invalid mount config for type \"bind\": bind source path does not exist: /tmp/x"
                    .into(),
            ..Error::new("Command failed: docker run")
        };
        assert!(hint(&error).unwrap().contains("not shared"));
    }
}
