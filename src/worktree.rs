//! Makes Git work in the container when the workspace is a linked worktree, whose `.git` is a file
//! that refers to the repository. https://github.com/devcontainers/cli/issues/796

use crate::js::{get_str, Obj};
use crate::log::{Level, Log};
use crate::paths;
use serde_json::Value;
use std::path::Path;

/// A folder of the host and where the container has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub source: String,
    pub target: String,
}

impl Mount {
    /// The value for `--mount`.
    pub fn arg(&self) -> String {
        let field = |name: &str, path: &str| {
            let quote = if path.contains(',') { "\"" } else { "" };
            format!("{quote}{name}={path}{quote}")
        };
        let (source, target) = (field("source", &self.source), field("target", &self.target));
        format!("type=bind,{source},{target}")
    }

    fn from_fields(fields: &Obj) -> Option<Self> {
        let get = |names: &[&str]| names.iter().find_map(|n| get_str(fields, n));
        Some(Mount {
            source: paths::resolve("/", get(&["source", "src"])?),
            target: paths::resolve("/", get(&["target", "dst", "destination"])?),
        })
    }

    /// From an object, or the value of `--mount`. Only with a source.
    fn parse(mount: &Value) -> Option<Self> {
        match mount {
            Value::Object(fields) => Self::from_fields(fields),
            Value::String(text) => Self::from_fields(&mount_fields(text)),
            _ => None,
        }
    }

    /// From the value of `--volume`, also as Docker Compose has it.
    fn parse_volume(volume: &Value) -> Option<Self> {
        let Value::String(text) = volume else {
            return Self::parse(volume);
        };
        let mut parts = text.split(':');
        Some(Mount {
            source: paths::resolve("/", parts.next()?),
            target: paths::resolve("/", parts.next()?),
        })
    }

    /// Where the container has a path of the host.
    fn map(&self, path: &str) -> Option<String> {
        let rest = strip_folder(path, &self.source)?;
        Some(paths::resolve(&self.target, rest))
    }
}

/// The path relative to the folder if it is there.
fn strip_folder<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(folder.trim_end_matches('/'))?;
    (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_start_matches('/'))
}

/// Splits comma-separated fields, which can be quoted.
fn mount_fields(text: &str) -> Obj {
    let mut quoted = false;
    let fields = text.split(|c| {
        quoted ^= c == '"';
        c == ',' && !quoted
    });
    let pair = |field: &str| {
        let field = field.trim_matches('"');
        let (name, value) = field.split_once('=')?;
        Some((name.to_owned(), value.into()))
    };
    fields.filter_map(pair).collect()
}

/// What `docker run` mounts.
pub fn single_mounts<'a>(
    values: impl Iterator<Item = &'a Value>,
    run_args: &[String],
) -> Vec<Mount> {
    let mut mounts: Vec<_> = values.filter_map(Mount::parse).collect();
    for (i, arg) in run_args.iter().enumerate() {
        let value = |names: &[&str]| {
            names.iter().find_map(|name| {
                if arg == name {
                    return run_args.get(i + 1).cloned();
                }
                let value = arg.strip_prefix(name)?.strip_prefix('=')?;
                Some(value.to_owned())
            })
        };
        if let Some(mount) = value(&["--mount"]) {
            mounts.extend(Mount::parse(&mount.into()));
        } else if let Some(volume) = value(&["-v", "--volume"]) {
            mounts.extend(Mount::parse_volume(&volume.into()));
        }
    }
    mounts
}

/// What Docker Compose mounts for the service, and what we add to it.
pub fn service_mounts<'a>(service: &Obj, added: impl Iterator<Item = &'a Value>) -> Vec<Mount> {
    let volumes = service.get("volumes").and_then(Value::as_array);
    let volumes = volumes.into_iter().flatten();
    let volumes = volumes.filter_map(Mount::parse_volume);
    volumes.chain(added.filter_map(Mount::parse)).collect()
}

/// A linked worktree on the host.
#[derive(Debug, PartialEq)]
struct Worktree {
    folder: String,
    /// The path of its data in the repository, as `.git` has it.
    git_dir: String,
    /// The path from there to the repository's `.git` folder.
    common_dir: String,
}

impl Worktree {
    /// The worktree that a folder is in. Submodules also have a file `.git`, but no `commondir`.
    fn find(folder: &str) -> Option<Self> {
        let folder = Path::new(folder)
            .ancestors()
            .find(|f| f.join(".git").exists())?;
        let text = std::fs::read_to_string(folder.join(".git")).ok()?;
        let git_dir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
        let folder = folder.to_string_lossy().into_owned();
        let on_host = Self::host_path(&folder, git_dir);
        let common_dir = std::fs::read_to_string(Path::new(&on_host).join("commondir")).ok()?;
        Some(Worktree {
            folder,
            git_dir: git_dir.to_owned(),
            common_dir: common_dir.trim().to_owned(),
        })
    }

    /// Relative paths start where the folder really is.
    fn host_path(folder: &str, git_dir: &str) -> String {
        let real = std::fs::canonicalize(folder);
        let real = real.map_or_else(|_| folder.to_owned(), |f| f.to_string_lossy().into_owned());
        paths::resolve(&real, git_dir)
    }

    /// The mount that lets Git find the repository from where the container has the worktree.
    fn mount(&self, mounts: &[Mount]) -> Option<Mount> {
        let container_folder = mounts.iter().rev().find_map(|m| m.map(&self.folder))?;
        let common = |git_dir: &str| paths::resolve(git_dir, &self.common_dir);
        let mount = Mount {
            source: common(&Self::host_path(&self.folder, &self.git_dir)),
            target: common(&paths::resolve(&container_folder, &self.git_dir)),
        };
        // The innermost mount decides what is there.
        let inside = |m: &&Mount| strip_folder(&mount.target, &m.target).is_some();
        let covering = mounts.iter().filter(inside).max_by_key(|m| m.target.len());
        let is_there = covering.is_some_and(|m| {
            m.target == mount.target || m.map(&mount.source).as_ref() == Some(&mount.target)
        });
        (!is_there).then_some(mount)
    }
}

/// The repository's `.git` folder on the host, if the folder is in a linked worktree.
pub fn common_dir(folder: &str) -> Option<String> {
    let tree = Worktree::find(folder)?;
    let git_dir = Worktree::host_path(&tree.folder, &tree.git_dir);
    Some(paths::resolve(&git_dir, &tree.common_dir))
}

/// The repository's `.git` folder, if the workspace is a linked worktree and the container would
/// not have it where Git looks for it. Nothing in the repository changes.
pub fn common_dir_mount(workspace_root: &str, mounts: &[Mount], log: &Log) -> Option<Mount> {
    let mount = Worktree::find(workspace_root)?.mount(mounts)?;
    if paths::dirname(&mount.target) == "/" {
        // Git would find it from any folder in the container.
        let text = format!(
            "Git will not work in the container: The worktree refers to its repository with a relative path that leads to {}. Use --mount-git-worktree-common-dir to mount both where the path is valid.",
            mount.target
        );
        log.write(&text, Level::Warning);
        return None;
    }
    let text = format!(
        "Mounting the repository of the Git worktree: {}",
        mount.source
    );
    log.write(&text, Level::Info);
    Some(mount)
}

/// All additional mounts of the merged configuration and the command line.
pub fn configured<'a>(merged: &'a Obj, more: &'a [Value]) -> impl Iterator<Item = &'a Value> {
    let mounts = merged.get("mounts").and_then(Value::as_array);
    mounts.into_iter().flatten().chain(more)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use serde_json::json;

    fn mount(source: &str, target: &str) -> Mount {
        Mount {
            source: source.into(),
            target: target.into(),
        }
    }

    fn worktree(git_dir: &str) -> Worktree {
        Worktree {
            folder: "/src/tree".into(),
            git_dir: git_dir.into(),
            common_dir: "../..".into(),
        }
    }

    #[test]
    fn absolute_paths() {
        let tree = worktree("/src/main/.git/worktrees/tree");
        let workspace = mount("/src/tree", "/workspaces/tree");
        let common = mount("/src/main/.git", "/src/main/.git");
        assert_eq!(
            tree.mount(std::slice::from_ref(&workspace)),
            Some(common.clone())
        );
        assert_eq!(tree.mount(&[]), None); // The worktree is not in the container.
        let same = mount("/src", "/src");
        assert_eq!(tree.mount(&[same]), None);
        assert_eq!(tree.mount(&[workspace.clone(), common.clone()]), None);
        // Something else is around it.
        let volume = mount("/data", "/src");
        assert_eq!(tree.mount(&[workspace, volume]), Some(common));
    }

    #[test]
    fn relative_paths() {
        let tree = worktree("../main/.git/worktrees/tree");
        let workspace = mount("/src/tree", "/workspaces/tree");
        let common = mount("/src/main/.git", "/workspaces/main/.git");
        assert_eq!(tree.mount(&[workspace]), Some(common));
        assert_eq!(tree.mount(&[mount("/src", "/w")]), None);
        let nested = worktree("../../.git/worktrees/tree");
        let target = nested
            .mount(&[mount("/src/tree", "/w/tree")])
            .unwrap()
            .target;
        assert_eq!(target, "/.git");
    }

    #[test]
    fn finds_worktrees() {
        let folder = BuildFolder::create().unwrap();
        let root = std::fs::canonicalize(&folder.0).unwrap();
        let root = root.to_string_lossy();
        let git_dir = format!("{root}/main/.git/worktrees/t");
        for dir in [&git_dir, &format!("{root}/t/sub"), &format!("{root}/m")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(format!("{git_dir}/commondir"), "../..\n").unwrap();
        std::fs::write(format!("{root}/t/.git"), format!("gitdir: {git_dir}\n")).unwrap();
        std::fs::write(format!("{root}/m/.git"), "gitdir: ../main/.git/modules/m\n").unwrap();
        let found = Worktree::find(&format!("{root}/t/sub")).unwrap();
        assert_eq!(found.folder, format!("{root}/t"));
        assert_eq!((found.git_dir, found.common_dir), (git_dir, "../..".into()));
        assert_eq!(Worktree::find(&format!("{root}/m")), None);
        assert_eq!(Worktree::find(&format!("{root}/main")), None);
    }

    #[test]
    fn reads_mounts() {
        let values = [
            json!("type=bind,\"source=/a,b\",target=/c,consistency=cached"),
            json!({"type": "bind", "source": "/d", "target": "/e/"}),
            json!("type=tmpfs,target=/t"),
        ];
        let run_args = ["-v", "/f:/g:ro", "--mount=type=bind,src=/h,dst=/i", "-v"];
        let run_args = run_args.map(str::to_owned);
        assert_eq!(
            single_mounts(values.iter(), &run_args),
            [
                mount("/a,b", "/c"),
                mount("/d", "/e"),
                mount("/f", "/g"),
                mount("/h", "/i")
            ]
        );
        assert_eq!(
            mount("/a,b", "/c").arg(),
            "type=bind,\"source=/a,b\",target=/c"
        );
        let service =
            json!({"volumes": ["/a:/b:cached", {"type": "bind", "source": "/c", "target": "/d"}]});
        assert_eq!(
            service_mounts(service.as_object().unwrap(), [].iter()),
            [mount("/a", "/b"), mount("/c", "/d")]
        );
    }
}
