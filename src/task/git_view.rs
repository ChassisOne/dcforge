//! For linked worktrees: a read-only folder with links that the container has instead of the
//! repository's `.git`.
//!
//! Git on the host replaces its files instead of writing to them. A read-only mount over a single
//! file goes away with the old one, but one of a folder stays. So the container has the whole `.git`
//! read-only at another path, and links to it for everything that is not a folder which Git in the
//! container writes to. The links are in the worktree's own data, so Git removes them with it.

use crate::error::Result;
use crate::paths;
use crate::worktree::{Mount, Protection, Worktree};
use std::path::Path;

/// Where the container has all of the repository's `.git`, read-only.
pub const GIT: &str = "/.dcforge/git";
/// The same, but only `packed-refs` is used from here. Git creates its lock file next to where the
/// link leads, and needs that to delete branches.
pub const PACKED: &str = "/.dcforge/packed";

/// The folders that are mounted if they exist, and whether read-only.
const FOLDERS: [(&str, bool); 9] = [
    ("objects", false),
    ("refs", false),
    ("logs", false),
    ("lfs", false),
    ("rr-cache", false),
    ("reftable", false),
    ("hooks", true),
    ("worktrees", true),
    ("modules", true),
];

/// Where the links are, in the worktree's data.
pub fn folder(own: &str) -> String {
    format!("{own}/dcforge")
}

/// The mounts that replace the repository's `.git` in the container. None for a main checkout, a
/// submodule, or a folder without Git, and if the configuration already has a mount there.
pub fn git_view(workspace_root: &str, mounts: &[Mount]) -> Result<Option<Vec<Mount>>> {
    let Some(tree) = Worktree::find(workspace_root) else {
        return Ok(None);
    };
    let own = tree.own_dir();
    let common = paths::resolve(&own, &tree.common_dir);
    let mut targets = Protection::new(mounts).targets(&common);
    let missing = tree.mount(mounts).map(|m| m.target);
    // Git would find it from any folder in the container.
    targets.extend(missing.filter(|t| paths::dirname(t) != "/" && !targets.contains(t)));
    if targets.is_empty() || mounts.iter().any(|m| targets.contains(&m.target)) {
        return Ok(None);
    }

    let mut needed = vec!["hooks", "worktrees", "logs"];
    if uses_lfs(&tree.folder, &common) {
        needed.push("lfs");
    }
    for name in needed {
        std::fs::create_dir_all(format!("{common}/{name}"))?;
    }
    let view = folder(&own);
    let folders: Vec<_> = FOLDERS
        .iter()
        .filter(|(name, _)| Path::new(&format!("{common}/{name}")).is_dir())
        .collect();
    for (name, _) in &folders {
        // From when it did not exist.
        let link = format!("{view}/{name}");
        if std::fs::read_link(&link).is_ok() {
            std::fs::remove_file(&link)?;
        }
    }
    write_view(&common, &own)?;

    let mount = |source: &str, target: String, read_only| Mount {
        source: source.to_owned(),
        target,
        read_only,
    };
    let mut added = vec![
        mount(&common, GIT.into(), true),
        mount(&common, PACKED.into(), false),
    ];
    let mut over_packed: Vec<_> = folders.iter().filter(|(_, ro)| *ro).map(|f| f.0).collect();
    // Files only if Git on the host rarely replaces them: each time needs another mount.
    over_packed.extend(
        ["config", "config.worktree", "info"]
            .iter()
            .filter(|f| exists(&format!("{common}/{f}"))),
    );
    for name in over_packed {
        let source = format!("{common}/{name}");
        added.push(mount(&source, format!("{PACKED}/{name}"), true));
    }
    for target in targets {
        added.push(mount(&view, target.clone(), true));
        for (name, read_only) in &folders {
            let source = format!("{common}/{name}");
            added.push(mount(&source, format!("{target}/{name}"), *read_only));
        }
    }
    Ok(Some(added))
}

/// Updates the links for a container that has them, as Git on the host can have created files.
pub fn update(workspace_root: &str) -> Result<()> {
    let Some(tree) = Worktree::find(workspace_root) else {
        return Ok(());
    };
    let own = tree.own_dir();
    if exists(&folder(&own)) {
        write_view(&paths::resolve(&own, &tree.common_dir), &own)?;
    }
    Ok(())
}

/// Creates or updates the folder with links on the host and returns its path. Links do not become
/// folders, as those would hide something in containers that do not have the mounts for them.
pub fn write_view(common: &str, own: &str) -> Result<String> {
    let view = folder(own);
    std::fs::create_dir_all(&view)?;
    for (name, _) in FOLDERS {
        let stub = format!("{view}/{name}");
        let is_there = std::fs::symlink_metadata(&stub).is_ok();
        if !is_there && Path::new(&format!("{common}/{name}")).is_dir() {
            std::fs::create_dir(&stub)?;
        }
    }
    // Those that Git looks for although they do not exist. Files can appear while it runs.
    let mut names: Vec<String> = [
        "config",
        "config.worktree",
        "shallow",
        "info",
        "packed-refs",
    ]
    .map(str::to_owned)
    .to_vec();
    for entry in std::fs::read_dir(common)? {
        names.extend(entry?.file_name().into_string());
    }
    // `commondir` would lead to another repository.
    names.retain(|n| n != "commondir" && !n.ends_with(".lock"));
    for name in &names {
        let link = format!("{view}/{name}");
        let folder = if name == "packed-refs" { PACKED } else { GIT };
        let target = format!("{folder}/{name}");
        match std::fs::symlink_metadata(&link) {
            Ok(info) if info.is_dir() => continue,
            Ok(_) if std::fs::read_link(&link).is_ok_and(|t| t == Path::new(&target)) => continue,
            _ => {}
        }
        // Another command could read it now.
        let new = format!("{view}/.{name}.{}", std::process::id());
        let _ = std::fs::remove_file(&new);
        std::os::unix::fs::symlink(&target, &new)?;
        std::fs::rename(&new, &link)?;
    }
    for entry in std::fs::read_dir(&view)? {
        let entry = entry?;
        let is_old = !entry
            .file_name()
            .to_str()
            .is_some_and(|n| names.iter().any(|name| name == n) || n.starts_with('.'));
        if is_old && entry.file_type()?.is_symlink() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(view)
}

fn uses_lfs(folder: &str, common: &str) -> bool {
    let has = |path: String, text: &str| {
        std::fs::read_to_string(path).is_ok_and(|content| content.contains(text))
    };
    has(format!("{common}/config"), "[filter \"lfs\"]")
        || has(format!("{folder}/.gitattributes"), "filter=lfs")
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use crate::worktree::Mount;
    use std::path::Path;

    /// A repository `main` with the worktree `t`, made by Git.
    struct Repository {
        root: String,
        common: String,
        own: String,
        _folder: BuildFolder,
    }

    impl Repository {
        fn new() -> Self {
            let folder = BuildFolder::create().unwrap();
            let root = std::fs::canonicalize(&folder.0).unwrap();
            let root = root.to_string_lossy().into_owned();
            let git = |args: &[&str]| {
                let mut command = std::process::Command::new("git");
                command.args(["-c", "user.name=t", "-c", "user.email=t@localhost"]);
                let status = command.args(args).current_dir(&root).status().unwrap();
                assert!(status.success(), "{args:?}");
            };
            git(&["init", "-q", "main"]);
            git(&["-C", "main", "commit", "-q", "--allow-empty", "-m", "one"]);
            git(&["-C", "main", "worktree", "add", "-q", "../t"]);
            Repository {
                common: format!("{root}/main/.git"),
                own: format!("{root}/main/.git/worktrees/t"),
                root,
                _folder: folder,
            }
        }

        fn mounts(&self) -> Vec<Mount> {
            let tree = format!("{}/t", self.root);
            vec![mount(&tree, "/workspaces/t", false)]
        }
    }

    fn mount(source: &str, target: &str, read_only: bool) -> Mount {
        Mount {
            source: source.into(),
            target: target.into(),
            read_only,
        }
    }

    fn link(view: &str, name: &str) -> Option<String> {
        let target = std::fs::read_link(format!("{view}/{name}")).ok()?;
        Some(target.to_str().unwrap().to_owned())
    }

    #[test]
    fn view_has_links_and_folders() {
        let r = Repository::new();
        let view = write_view(&r.common, &r.own).unwrap();
        assert_eq!(view, format!("{}/dcforge", r.own));
        for name in ["config", "HEAD", "shallow", "info", "config.worktree"] {
            let expected = format!("/.dcforge/git/{name}");
            assert_eq!(link(&view, name), Some(expected));
        }
        let packed = link(&view, "packed-refs").unwrap();
        assert_eq!(packed, "/.dcforge/packed/packed-refs");
        for dir in ["objects", "refs", "logs", "hooks", "worktrees"] {
            let info = std::fs::symlink_metadata(format!("{view}/{dir}")).unwrap();
            assert!(info.is_dir(), "{dir}");
        }
        assert!(std::fs::symlink_metadata(format!("{view}/commondir")).is_err());
        assert!(!Path::new(&format!("{}/rr-cache", r.common)).exists());
    }

    #[test]
    fn view_is_updated() {
        let r = Repository::new();
        let file = format!("{}/foo", r.common);
        for name in ["foo", "commondir", "index.lock"] {
            std::fs::write(format!("{}/{name}", r.common), "").unwrap();
        }
        let view = write_view(&r.common, &r.own).unwrap();
        assert!(link(&view, "foo").is_some());
        assert_eq!(link(&view, "commondir"), None);
        assert_eq!(link(&view, "index.lock"), None);
        std::fs::remove_file(&file).unwrap();
        std::fs::write(format!("{}/bar", r.common), "").unwrap();
        // A container could have the link, so it does not become a folder.
        std::fs::create_dir(format!("{}/lfs", r.common)).unwrap();
        std::os::unix::fs::symlink("/.dcforge/git/lfs", format!("{view}/lfs")).unwrap();
        write_view(&r.common, &r.own).unwrap();
        assert_eq!(link(&view, "foo"), None);
        assert!(link(&view, "bar").is_some() && link(&view, "lfs").is_some());
        assert!(link(&view, "config").is_some());
        // But for a new container.
        git_view(&format!("{}/t", r.root), &r.mounts()).unwrap();
        assert_eq!(link(&view, "lfs"), None);
        assert!(Path::new(&format!("{view}/lfs")).is_dir());
    }

    #[test]
    fn view_mounts() {
        let r = Repository::new();
        let tree = format!("{}/t", r.root);
        let found = git_view(&tree, &r.mounts()).unwrap().unwrap();
        let git = |name: &str| format!("{}{name}", r.common);
        let expected = [
            mount(&r.common, "/.dcforge/git", true),
            mount(&r.common, "/.dcforge/packed", false),
            mount(&git("/hooks"), "/.dcforge/packed/hooks", true),
            mount(&git("/worktrees"), "/.dcforge/packed/worktrees", true),
            mount(&git("/config"), "/.dcforge/packed/config", true),
            mount(&git("/info"), "/.dcforge/packed/info", true),
            mount(&format!("{}/dcforge", r.own), &r.common, true),
            mount(&git("/objects"), &git("/objects"), false),
            mount(&git("/refs"), &git("/refs"), false),
            mount(&git("/logs"), &git("/logs"), false),
            mount(&git("/hooks"), &git("/hooks"), true),
            mount(&git("/worktrees"), &git("/worktrees"), true),
        ];
        assert_eq!(found, expected);
        // The configuration has a mount of its own there, which can't be replaced.
        let own = [r.mounts(), vec![mount(&r.common, &r.common, false)]].concat();
        assert_eq!(git_view(&tree, &own).unwrap(), None);
        // The worktree is not in the container.
        assert_eq!(git_view(&tree, &[]).unwrap(), None);
    }

    #[test]
    fn main_checkout_has_no_view() {
        let r = Repository::new();
        let main = format!("{}/main", r.root);
        let mounts = [mount(&main, "/w", false)];
        assert_eq!(git_view(&main, &mounts).unwrap(), None);
    }

    #[test]
    fn creates_lfs_only_if_used() {
        let r = Repository::new();
        let tree = format!("{}/t", r.root);
        let lfs = format!("{}/lfs", r.common);
        git_view(&tree, &r.mounts()).unwrap();
        assert!(!Path::new(&lfs).exists());
        std::fs::write(format!("{tree}/.gitattributes"), "*.bin filter=lfs\n").unwrap();
        let found = git_view(&tree, &r.mounts()).unwrap().unwrap();
        assert!(found.contains(&mount(&lfs, &lfs, false)));
    }
}
