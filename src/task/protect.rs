//! Finds read-only mounts that went away, and puts them back while the container runs.
//!
//! Git writes a new file and renames it over the old one. In a container with the folder, a mount over
//! the old file then goes away, and the new file is as writable as the folder.

use super::state::parse_time;
use crate::bridge;
use crate::docker::{self, Docker};
use crate::error::Result;
use crate::log::Level;
use crate::paths;
use crate::worktree::strip_folder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// It has the rights to change mounts, so it is not an image that agents can change.
/// The digest is that of `debian:bookworm-slim` for all platforms.
pub const HELPER_IMAGE: &str =
    "docker.io/library/debian@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c";

/// macOS: The virtual machine can have the old file, with its mount, for this long.
pub const SETTLE: Duration =
    Duration::from_millis(if cfg!(target_os = "macos") { 1500 } else { 0 });

/// A read-only file or folder: where the host and where the container has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Guarded {
    pub source: String,
    pub target: String,
}

/// All read-only mounts of files and folders over themselves: they lie in another mount that has the
/// same there. Only then what the host does takes them away. `mounts` is `Mounts` in the details of
/// the container.
pub fn guarded(mounts: &Value) -> Vec<Guarded> {
    let get = |mount: &Value| {
        let source = mount["Source"].as_str()?;
        let source = source.strip_prefix("/host_mnt").unwrap_or(source); // Docker Desktop.
        let target = mount["Destination"].as_str()?;
        let (source, target) = (source.to_owned(), target.to_owned());
        Some((Guarded { source, target }, mount["RW"] == false))
    };
    let mounts: Vec<_> = mounts.as_array().into_iter().flatten().collect();
    let mounts: Vec<_> = mounts.into_iter().filter_map(get).collect();
    let is_over_itself = |file: &Guarded| {
        let around = mounts
            .iter()
            .map(|(m, _)| m)
            .filter(|m| strip_folder(&file.target, &m.target).is_some_and(|rest| !rest.is_empty()));
        around.max_by_key(|m| m.target.len()).is_some_and(|m| {
            let path = strip_folder(&file.target, &m.target).unwrap_or("");
            paths::resolve(&m.source, path) == file.source
        })
    };
    let files = mounts.iter().filter(|(m, ro)| *ro && is_over_itself(m));
    let mut files: Vec<_> = files.map(|(m, _)| m.clone()).collect();
    // Docker lists them in another order each time.
    files.sort_unstable_by(|a, b| a.target.cmp(&b.target));
    files
}

/// Inode and change time of each file, and only the inode of folders. None if there is nothing.
pub fn fingerprint(files: &[Guarded]) -> Vec<Option<(u64, i64)>> {
    let of = |file: &Guarded| {
        let info = std::fs::symlink_metadata(&file.source).ok()?;
        let changed = if info.is_dir() { 0 } else { changed(&info) };
        Some((info.ino(), changed))
    };
    files.iter().map(of).collect()
}

/// In nanoseconds since 1970.
fn changed(info: &std::fs::Metadata) -> i64 {
    info.ctime() * 1_000_000_000 + info.ctime_nsec()
}

pub fn has_helper(docker: &Docker) -> bool {
    docker.capture(&["image", "inspect", HELPER_IMAGE]).is_ok()
}

/// Pulls the helper image if it is not there, so that `restore` is fast and works offline.
pub fn prepare_helper(docker: &Docker) -> Result<()> {
    if !has_helper(docker) {
        let text = "Pulling a small image that protects the files of Git.";
        docker.log.write(text, Level::Info);
        docker.capture(&["pull", "-q", HELPER_IMAGE])?;
    }
    Ok(())
}

/// Mounts what is not read-only anymore. Returns the files that it could not protect.
pub fn restore(docker: &Docker, container: &str, files: &[Guarded]) -> Result<Vec<Guarded>> {
    let mut wait = Duration::ZERO;
    let mut pairs = Vec::new();
    let mut failed = Vec::new();
    for file in files {
        let source = std::path::Path::new(&file.source);
        if !source.exists() {
            create_again(source)?;
        }
        let sum = match std::fs::metadata(source) {
            Ok(info) => {
                let age = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                let changed = Duration::from_nanos(changed(&info).try_into().unwrap_or(0));
                wait = wait.max(SETTLE.saturating_sub(age.saturating_sub(changed)));
                if info.is_dir() {
                    "-".to_owned()
                } else {
                    let hash = Sha256::digest(std::fs::read(source)?);
                    hash.iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .concat()
                }
            }
            Err(_) => {
                failed.push(file.clone());
                continue;
            }
        };
        pairs.extend([file.target.clone(), sum]);
    }
    if pairs.is_empty() {
        return Ok(failed);
    }
    std::thread::sleep(wait);
    let pid = format!("container:{container}");
    let mut args = vec![
        "run",
        "--rm",
        "--pull=never",
        "--network",
        "none",
        "--pid",
        &pid,
    ];
    args.extend(["--cap-drop", "ALL", "--cap-add", "SYS_ADMIN"]);
    args.extend(["--cap-add", "SYS_PTRACE", "--cap-add", "SYS_CHROOT"]);
    // Its profile does not permit mounts. That for system calls does with these rights.
    args.extend(["--security-opt", "apparmor=unconfined", "-u", "0"]);
    let labels = docker.image_labels();
    args.extend(labels.iter().flat_map(|label| ["--label", label]));
    args.extend(["--entrypoint", "sh", HELPER_IMAGE, "-c"]);
    args.extend([include_str!("../../assets/protect.sh"), "protect"]);
    args.extend(pairs.iter().map(String::as_str));
    let output = docker.capture(&args)?;
    let lost = output.lines().filter(|l| !l.is_empty());
    let lost = lost.filter_map(|target| files.iter().find(|f| f.target == target));
    failed.extend(lost.cloned());
    Ok(failed)
}

/// Git removes `worktrees` with the last one. The container could create what is missing.
fn create_again(path: &std::path::Path) -> std::io::Result<()> {
    if !path.parent().is_some_and(std::path::Path::is_dir) {
        return Ok(()); // The repository is gone.
    }
    match path.file_name().and_then(|n| n.to_str()) {
        Some("worktrees" | "hooks") => std::fs::create_dir(path),
        Some("config.worktree") => std::fs::write(path, ""),
        _ => Ok(()),
    }
}

/// What the files were when all of them were protected, and since when the container runs.
pub type State = (Option<String>, Vec<Option<(u64, i64)>>);

/// Protects the files of a running container again if they changed since the last time.
/// `last` is the state from then, and is updated if that worked. Else returns a warning.
pub fn check(docker: &Docker, container: &Value, last: &mut Option<State>) -> Option<String> {
    let files = guarded(&container["Mounts"]);
    let now = fingerprint(&files);
    let started = container["State"]["StartedAt"].as_str().map(str::to_owned);
    let same_start = last.as_ref().filter(|(s, _)| *s == started);
    let is_first = same_start.is_none();
    // All were protected at the start.
    let since = started.as_deref().and_then(parse_time);
    let since = since.and_then(|s| i64::try_from(s).ok()).unwrap_or(0);
    let is_after = |file: &Guarded, since: i64| {
        std::fs::symlink_metadata(&file.source).map_or(true, |i| i.ctime() > since)
    };
    let changed: Vec<_> = match same_start {
        Some((_, before)) => {
            let pairs = files.iter().zip(before.iter().zip(&now));
            let changed = pairs.filter(|(_, (a, b))| a != b || b.is_none());
            changed.map(|(file, _)| file.clone()).collect()
        }
        None => {
            let changed = files.iter().filter(|f| is_after(f, since - 1));
            changed.cloned().collect()
        }
    };
    if !changed.is_empty() {
        let failed = restore(docker, docker::id(container), &changed);
        let mut failed = failed.unwrap_or_else(|e| {
            let text = format!("Can't protect the files of Git: {e}");
            docker.log.write(&text, Level::Debug);
            changed
        });
        if is_first {
            // We can have created them just before the start, and clocks can differ a bit.
            failed.retain(|f| is_after(f, since + 1));
        }
        if !failed.is_empty() {
            return Some(warning(&failed));
        }
    }
    *last = Some((started, now));
    planted(&files)
}

/// A file that containers can create, and that leads Git on the host to another repository. Git
/// itself only has it in the folders of linked worktrees.
fn planted(files: &[Guarded]) -> Option<String> {
    let folders = files.iter().filter_map(|f| f.source.strip_suffix("/hooks"));
    let mut files = folders.map(|folder| format!("{folder}/commondir"));
    let file = files.find(|f| std::fs::symlink_metadata(f).is_ok())?;
    Some(format!("'{file}' makes Git on this computer use another repository, whose configuration can run commands. Git does not create it there. Remove it, and look at what created it."))
}

/// The container only gets its mounts back when it starts, which would end what runs in it.
fn warning(files: &[Guarded]) -> String {
    let mut files: Vec<_> = files.iter().map(|f| f.source.as_str()).collect();
    files.sort_unstable();
    files.dedup();
    format!(
        "Git on this computer replaced {} after the environment started, so it is not read-only in the container anymore. 'dcforge task pause' and then 'dcforge task resume' protect it again.",
        files.join(", ")
    )
}

/// `check` for a command, with the state in a file.
pub fn check_task(docker: &Docker, task: &str, container: &Value) -> Result<()> {
    // Not where sandboxes can write, who could then claim that all is protected.
    let folder = format!("{}/guard", bridge::config_dir()?);
    std::fs::create_dir_all(&folder)?;
    let mut options = std::fs::OpenOptions::new();
    let options = options.create(true).truncate(false).read(true).write(true);
    let mut file = options.open(format!("{folder}/{task}.json"))?;
    // SAFETY: The file is open. If it fails, two commands do the same.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut last = parse_state(&text);
    if let Some(warning) = check(docker, container, &mut last) {
        docker.log.write(&warning, Level::Warning);
    }
    if let Some((started, files)) = last {
        file.rewind()?;
        file.set_len(0)?;
        file.write_all(json!([started, files]).to_string().as_bytes())?;
    }
    Ok(())
}

fn parse_state(text: &str) -> Option<State> {
    let value: Value = serde_json::from_str(text).ok()?;
    let file = |f: &Value| Some((f[0].as_u64()?, f[1].as_i64()?));
    let files = value[1].as_array()?.iter().map(file).collect();
    Some((value[0].as_str().map(str::to_owned), files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use crate::worktree::{self, Mount};
    use std::path::Path;
    use std::process::Command;

    fn git(folder: &str, args: &[&str]) {
        let mut command = Command::new("git");
        command.args(["-c", "user.name=t", "-c", "user.email=t@localhost"]);
        command.args(["-c", "protocol.file.allow=always"]);
        let output = command.args(args).current_dir(folder).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    /// `Mounts` in the details of a container.
    fn details(mounts: &[Mount]) -> Value {
        let mount = |m: &Mount| json!({"Type": "bind", "Source": m.source, "Destination": m.target, "RW": !m.read_only});
        mounts.iter().map(mount).collect()
    }

    fn mount(source: &str, target: &str, read_only: bool) -> Mount {
        Mount {
            source: source.into(),
            target: target.into(),
            read_only,
        }
    }

    #[test]
    fn guards_all_single_files() {
        let folder = BuildFolder::create().unwrap();
        let root = std::fs::canonicalize(&folder.0).unwrap();
        let root = root.to_str().unwrap();
        for name in ["main", "source"] {
            git(root, &["init", "-q", name]);
            let args = ["-C", name, "commit", "-q", "--allow-empty", "-m", "one"];
            git(root, &args);
        }
        git(root, &["-C", "main", "worktree", "add", "-q", "../a"]);
        git(root, &["-C", "main", "worktree", "add", "-q", "../b"]);
        let args = ["submodule", "--quiet", "add", "../source", "sm"];
        git(
            &format!("{root}/b"),
            &[
                "-C",
                ".",
                args[0],
                args[1],
                args[2],
                &format!("{root}/source"),
                args[4],
            ],
        );
        for (tree, pointers) in [("main", 0), ("a", 1), ("b", 1)] {
            let tree = format!("{root}/{tree}");
            // Twice, as the container also has it where the configuration says.
            let own = [
                mount(&tree, &tree, false),
                mount(&tree, "/workspaces/x", false),
            ];
            let added = worktree::protected_mounts(&tree, &own).unwrap();
            let all = [own.to_vec(), added.clone()].concat();
            let found = guarded(&details(&all));
            let files = added
                .iter()
                .filter(|m| m.read_only && Path::new(&m.source).is_file());
            let mut count = 0;
            for file in files {
                let expected = Guarded {
                    source: file.source.clone(),
                    target: file.target.clone(),
                };
                assert!(found.contains(&expected), "{file:?}: {found:?}");
                count += 1;
            }
            assert!(count >= 2, "{added:?}");
            let twice = found.iter().filter(|f| f.source == format!("{tree}/.git"));
            assert_eq!(twice.count(), pointers * 2, "{found:?}");
        }
    }

    /// Docker lists the mounts in another order each time.
    #[test]
    fn same_in_any_order() {
        let mut mounts = vec![
            mount("/r", "/r", false),
            mount("/r/.git", "/r/.git", false),
            mount("/r/.git/config", "/r/.git/config", true),
            mount("/r/.git/hooks", "/r/.git/hooks", true),
        ];
        let found = guarded(&details(&mounts));
        assert_eq!(found.len(), 2);
        mounts.reverse();
        assert_eq!(guarded(&details(&mounts)), found);
    }

    #[test]
    fn ignores_files_outside() {
        let mounts = details(&[
            mount("/w", "/w", false),
            mount("/home/u/.gitconfig", "/root/x", true),
            mount("/home/u/x", "/w/x", true), // Something else is there on the host.
            mount("/w/rw", "/w/rw", false),
            mount("/w/ro", "/w/ro", true),
        ]);
        let expected = Guarded {
            source: "/w/ro".into(),
            target: "/w/ro".into(),
        };
        assert_eq!(guarded(&mounts), [expected]);
        assert!(guarded(&Value::Null).is_empty());
    }

    #[test]
    fn fingerprint_sees_replaced_file() {
        let folder = BuildFolder::create().unwrap();
        let path = |name: &str| folder.0.join(name).to_str().unwrap().to_owned();
        for name in ["a", "b"] {
            std::fs::write(path(name), "same").unwrap();
        }
        std::fs::create_dir(path("folder")).unwrap();
        let file = |name: &str| Guarded {
            source: path(name),
            target: String::new(),
        };
        let files = [file("a"), file("folder"), file("none")];
        let first = fingerprint(&files);
        assert_eq!(first, fingerprint(&files));
        assert!(first[0].is_some() && first[1].is_some() && first[2].is_none());
        // Git renames the new file over the old one. What is in a folder does not matter.
        std::fs::rename(path("b"), path("a")).unwrap();
        std::fs::write(path("folder/x"), "").unwrap();
        let second = fingerprint(&files);
        assert_ne!(first[0], second[0]);
        assert_eq!(first[1], second[1]);
    }
}
