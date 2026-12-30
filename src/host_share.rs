//! Which folders of a Mac the virtual machine with Docker can mount.

use crate::docker::Docker;
use crate::error::{Error, Result};
use crate::yaml;
use std::path::{Path, PathBuf};

pub const DOCKER_DESKTOP_FOLDERS: &[&str] =
    &["/Users", "/Volumes", "/private", "/tmp", "/var/folders"];

const DOCKER_DESKTOP: &str = "Docker Desktop";

/// The virtual machine of a Docker host, and the folders that it has.
struct Machine {
    name: &'static str,
    folders: Vec<String>,
}

fn machine(docker: &Docker) -> Option<Machine> {
    let inspect = |format: &str| {
        let text = docker.capture(&["context", "inspect", "--format", format]);
        text.ok().map(|t| t.trim().to_owned())
    };
    let variable = std::env::var("DOCKER_HOST").ok().filter(|h| !h.is_empty());
    let host = match variable {
        Some(host) => host,
        None => {
            let found = inspect("{{.Name}} {{.Endpoints.docker.Host}}")?;
            let (name, host) = found.split_once(' ')?;
            if name == "desktop-linux" {
                return Some(docker_desktop());
            }
            host.to_owned()
        }
    };
    if host.ends_with("/.docker/run/docker.sock") {
        return Some(docker_desktop());
    }
    let yaml = std::fs::read_to_string(colima_file(&host)?).ok()?;
    Some(Machine {
        name: "colima",
        folders: colima_folders(&yaml, &std::env::var("HOME").ok()?),
    })
}

fn docker_desktop() -> Machine {
    let folders = DOCKER_DESKTOP_FOLDERS.iter().map(|f| f.to_string());
    Machine {
        name: DOCKER_DESKTOP,
        folders: folders.collect(),
    }
}

/// The configuration of the profile whose socket it is. The folder can be another one than
/// `~/.colima`, for example with COLIMA_HOME.
fn colima_file(host: &str) -> Option<String> {
    let folder = host.strip_prefix("unix://")?.strip_suffix("/docker.sock")?;
    let folder = if folder.ends_with("/.colima") {
        format!("{folder}/default") // As before there were profiles.
    } else {
        folder.to_owned()
    };
    Some(format!("{folder}/colima.yaml"))
}

/// The folders in colima's configuration, by default the home folder.
pub fn colima_folders(text: &str, home: &str) -> Vec<String> {
    let config = yaml::parse(text).unwrap_or_default();
    let mounts = config["mounts"].as_array().into_iter().flatten();
    let folders: Vec<_> = mounts
        .filter_map(|mount| mount["location"].as_str())
        .map(|folder| match folder.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
            _ => folder.to_owned(),
        })
        .collect();
    if folders.is_empty() {
        return vec![home.to_owned(), "/tmp/colima".into()];
    }
    folders
}

/// Whether the path is one of the folders or in one.
pub fn is_shared(path: &str, folders: &[String]) -> bool {
    // For example, /tmp is a link.
    let real = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let path = real(path);
    let is_in =
        |folder: &String| path.starts_with(Path::new(folder)) || path.starts_with(real(folder));
    folders.iter().any(is_in)
}

/// Fails on macOS if containers can't mount the workspace folder. Not if that is unknown.
pub fn check_workspace(path: &str, docker: &Docker) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let problem = machine(docker).and_then(|machine| problem(path, &machine));
    problem.map_or(Ok(()), |text| Err(Error::described(text)))
}

fn problem(path: &str, machine: &Machine) -> Option<String> {
    let (name, folders) = (machine.name, machine.folders.join(", "));
    // Docker Desktop has more folders if its settings say so, and explains itself if it fails.
    let is_known = name != DOCKER_DESKTOP;
    (is_known && !is_shared(path, &machine.folders)).then(|| format!("The workspace folder {path} is not shared with Docker's virtual machine ({name}), so containers can't mount it. Move it into one of: {folders}, or add it to the VM's shared folders."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(folders: &[&str]) -> Vec<String> {
        folders.iter().map(|f| f.to_string()).collect()
    }

    #[test]
    fn colima_defaults() {
        for yaml in ["mounts: []\n", "cpu: 2\n", "mounts:\n"] {
            let folders = colima_folders(yaml, "/Users/u");
            assert_eq!(folders, ["/Users/u", "/tmp/colima"]);
        }
    }

    #[test]
    fn colima_mounts() {
        let yaml = "mounts:\n  - location: ~/src\n    writable: true\n  - location: /opt/x\n  - location: '~'\n";
        let folders = colima_folders(yaml, "/Users/u");
        assert_eq!(folders, ["/Users/u/src", "/opt/x", "/Users/u"]);
    }

    #[test]
    fn colima_files() {
        let file = |host: &str| colima_file(host);
        let expected = "/Users/u/.colima/default/colima.yaml";
        assert_eq!(
            file("unix:///Users/u/.colima/default/docker.sock").as_deref(),
            Some(expected)
        );
        assert_eq!(
            file("unix:///Users/u/.colima/docker.sock").as_deref(),
            Some(expected)
        );
        assert_eq!(file("tcp://127.0.0.1:2375"), None);
    }

    #[test]
    fn docker_desktop_can_share_more() {
        // Its settings can have other folders, which only it knows.
        assert_eq!(problem("/opt/x", &docker_desktop()), None);
        let machine = Machine {
            name: "colima",
            folders: owned(&["/Users/u"]),
        };
        assert!(problem("/opt/x", &machine).unwrap().contains("not shared"));
        assert_eq!(problem("/Users/u/x", &machine), None);
    }

    #[test]
    fn shared_paths() {
        let folders = owned(&["/Users/u", "/opt/"]);
        for path in ["/Users/u", "/Users/u/a", "/opt/x"] {
            assert!(is_shared(path, &folders), "{path}");
        }
        for path in ["/Users/u2", "/Users", "/tmp"] {
            assert!(!is_shared(path, &folders), "{path}");
        }
        // Folders can be links, like /tmp.
        let folder = crate::build::BuildFolder::create().unwrap();
        let link = folder.0.join("link");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let link = link.to_string_lossy().into_owned();
        assert!(is_shared("/dev", &[link]));
    }
}
