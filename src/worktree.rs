//! Makes Git work in the container when the workspace is a linked worktree, whose `.git` is a file
//! that refers to the repository. https://github.com/devcontainers/cli/issues/796

use crate::error::Result;
use crate::js::{get_str, to_js_string, Obj};
use crate::log::{Level, Log};
use crate::paths;
use crate::task::git_view;
use serde_json::Value;
use std::path::Path;

/// A folder of the host and where the container has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

impl Mount {
    /// The value for `--mount`.
    pub fn arg(&self) -> String {
        let field = |name: &str, path: &str| {
            let quote = if path.contains(',') { "\"" } else { "" };
            format!("{quote}{name}={path}{quote}")
        };
        let (source, target) = (field("source", &self.source), field("target", &self.target));
        let read_only = if self.read_only { ",readonly" } else { "" };
        format!("type=bind,{source},{target}{read_only}")
    }

    fn from_fields(fields: &Obj) -> Option<Self> {
        let get = |names: &[&str]| names.iter().find_map(|n| get_str(fields, n));
        Some(Mount {
            source: paths::resolve("/", get(&["source", "src"])?),
            target: paths::resolve("/", get(&["target", "dst", "destination"])?),
            read_only: false,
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
            read_only: false,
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
pub(crate) struct Worktree {
    pub(crate) folder: String,
    /// The path of its data in the repository, as `.git` has it.
    git_dir: String,
    /// The path from there to the repository's `.git` folder.
    pub(crate) common_dir: String,
}

impl Worktree {
    /// The worktree that a folder is in. Submodules also have a file `.git`, but no `commondir`.
    pub(crate) fn find(folder: &str) -> Option<Self> {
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

    /// Its data in the repository.
    pub(crate) fn own_dir(&self) -> String {
        Self::host_path(&self.folder, &self.git_dir)
    }

    /// Relative paths start where the folder really is.
    fn host_path(folder: &str, git_dir: &str) -> String {
        let real = std::fs::canonicalize(folder);
        let real = real.map_or_else(|_| folder.to_owned(), |f| f.to_string_lossy().into_owned());
        paths::resolve(&real, git_dir)
    }

    /// The mount that lets Git find the repository from where the container has the worktree.
    pub(crate) fn mount(&self, mounts: &[Mount]) -> Option<Mount> {
        let container_folder = mounts.iter().rev().find_map(|m| m.map(&self.folder))?;
        let common = |git_dir: &str| paths::resolve(git_dir, &self.common_dir);
        let mount = Mount {
            source: common(&Self::host_path(&self.folder, &self.git_dir)),
            target: common(&paths::resolve(&container_folder, &self.git_dir)),
            read_only: false,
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

/// The folder with `.git` that the workspace is in, and the folder with the repository's data, which
/// can be in another place for linked worktrees and submodules.
pub fn repository(workspace_root: &str) -> Option<(String, String)> {
    let mut folders = Path::new(workspace_root).ancestors();
    let folder = folders.find(|f| f.join(".git").exists())?;
    let folder = folder.to_string_lossy().into_owned();
    let pointer = format!("{folder}/.git");
    if Path::new(&pointer).is_dir() {
        return Some((folder, pointer));
    }
    let common = common_dir(&folder).or_else(|| {
        // A submodule.
        let text = std::fs::read_to_string(&pointer).ok()?;
        let git_dir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?;
        Some(Worktree::host_path(&folder, git_dir.trim()))
    })?;
    Some((folder, common))
}

/// Mounts over the repository's `.git` so that the container can't plant what Git on the host runs
/// or follows. They nest, and each comes after those around it.
///
/// For a linked worktree they include the repository itself, see `git_view`. This task's own entry
/// in `worktrees` is read-write there, its pointer files read-only again.
///
/// `mounts` are those of the container, as for `common_dir_mount`. May create an empty `hooks` or
/// `worktrees` folder, or an empty `config.worktree` file, on the host so they can be mounted.
pub fn protected_mounts(workspace_root: &str, mounts: &[Mount]) -> Result<Vec<Mount>> {
    let Some((folder, common)) = repository(workspace_root) else {
        return Ok(Vec::new());
    };
    let pointer = format!("{folder}/.git");
    let own = Worktree::find(&folder).map(|w| w.own_dir());
    let view = git_view::git_view(workspace_root, mounts)?;
    // With what the view adds, as the paths below are in it.
    let repositories = view
        .iter()
        .flatten()
        .filter(|m| m.target != git_view::PACKED);
    let own_view = own.as_ref().map(|own| git_view::folder(own));
    let repositories = repositories.filter(|m| Some(&m.source) == own_view.as_ref());
    let repositories = repositories.map(|m| Mount {
        source: common.clone(),
        ..m.clone()
    });
    let mounts: Vec<_> = mounts.iter().cloned().chain(repositories).collect();
    let mut protection = Protection::new(&mounts);
    if let Some(view) = &view {
        protection.added.extend(view.iter().cloned());
    } else {
        protection.git_dir(&common)?;
    }
    if Path::new(&pointer).is_file() {
        protection.add(&pointer, true);
    }
    if view.is_none() {
        protection.add_folder(&format!("{common}/worktrees"))?;
    }
    if let Some(own) = &own {
        protection.add(own, false);
        for name in ["commondir", "gitdir"] {
            protection.add(&format!("{own}/{name}"), true);
        }
        protection.add_file(&format!("{own}/config.worktree"))?;
        if view.is_some() {
            protection.add(&git_view::folder(own), true);
        }
        protection.add_back_pointer(&pointer, own);
    }
    if view.is_none() {
        protection.modules(&format!("{common}/modules"))?;
    }
    if let Some(own) = &own {
        protection.modules(&format!("{own}/modules"))?;
    }
    if let (Some(_), None) = (&own, &view) {
        // Of the main worktree. Files that do not exist are not necessary for Git.
        for name in ["HEAD", "index"] {
            let path = format!("{common}/{name}");
            if exists(&path) {
                protection.add(&path, true);
            }
        }
    }
    Ok(protection.added)
}

/// The read-only files and folders of the repository that are others now than when the container
/// started, in seconds since 1970. Git writes a new file and renames it, and with the old one its
/// mount goes away. `mounts` are those in the details of the container.
///
/// Without `HEAD` and `index` of the main worktree, which change all the time and can't run anything.
pub fn replaced(workspace_root: &str, mounts: &Value, started: u64) -> Vec<String> {
    let Some((folder, common)) = repository(workspace_root) else {
        return Vec::new();
    };
    let real = |path: &str| {
        let real = std::fs::canonicalize(path);
        real.map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned())
    };
    let (folder, common) = (real(&folder), real(&common));
    let is_of_git = |path: &str| match strip_folder(path, &common) {
        Some(name) => !matches!(name, "HEAD" | "index"),
        None => strip_folder(path, &folder).is_some() && paths::basename(path) == ".git",
    };
    let is_new = |path: &str| {
        let Ok(created) = std::fs::metadata(path).and_then(|m| m.created()) else {
            return !exists(path); // Not all file systems know the time.
        };
        let created = created.duration_since(std::time::UNIX_EPOCH);
        // The clock of a virtual machine can be a bit behind.
        created.is_ok_and(|time| time.as_secs() > started + 1)
    };
    let mut found = Vec::new();
    for mount in mounts.as_array().into_iter().flatten() {
        let source = mount["Source"].as_str().unwrap_or("");
        let source = source.strip_prefix("/host_mnt").unwrap_or(source); // Docker Desktop.
        let is_protected = mount["RW"] == false && is_of_git(source);
        if is_protected && is_new(source) && !found.iter().any(|f| f == source) {
            found.push(source.to_owned());
        }
    }
    found
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// Collects the mounts over those of the container.
pub(crate) struct Protection {
    mounts: Vec<Mount>,
    added: Vec<Mount>,
}

impl Protection {
    pub(crate) fn new(mounts: &[Mount]) -> Self {
        // The paths of the repository do not have links, those of mounts could.
        let real = |mount: &Mount| {
            let source = std::fs::canonicalize(&mount.source);
            let source = source.map(|s| s.to_string_lossy().into_owned());
            Mount {
                source: source.unwrap_or_else(|_| mount.source.clone()),
                ..mount.clone()
            }
        };
        Protection {
            mounts: mounts.iter().map(real).collect(),
            added: Vec::new(),
        }
    }

    /// Everywhere where the container has the path.
    pub(crate) fn targets(&self, path: &str) -> Vec<String> {
        let real = std::fs::canonicalize(path);
        let real = real.map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned());
        let mut found = Vec::new();
        for (i, mount) in self.mounts.iter().enumerate() {
            let Some(target) = mount.map(&real).or_else(|| mount.map(path)) else {
                continue;
            };
            // Another mount can be over it. The last one of the same target counts.
            let is_hidden = self.mounts.iter().enumerate().any(|(j, other)| {
                let is_inner = (other.target.len(), j) > (mount.target.len(), i);
                is_inner && strip_folder(&target, &other.target).is_some()
            });
            if !is_hidden && !found.contains(&target) {
                found.push(target);
            }
        }
        found
    }

    fn add(&mut self, path: &str, read_only: bool) {
        for target in self.targets(path) {
            self.added.push(Mount {
                source: path.to_owned(),
                target,
                read_only,
            });
        }
    }

    /// Mounts the file `.git` of the worktree also where `gitdir` says that it is. Otherwise Git in the
    /// container takes the worktree for deleted, and `git worktree prune` removes its data.
    fn add_back_pointer(&mut self, pointer: &str, own: &str) {
        let Ok(text) = std::fs::read_to_string(format!("{own}/gitdir")) else {
            return;
        };
        for git_dir in self.targets(own) {
            let target = paths::resolve(&git_dir, text.trim());
            // Docker would create the file on the host if a folder of it is mounted there.
            let is_mounted = self
                .mounts
                .iter()
                .any(|m| strip_folder(&target, &m.target).is_some());
            if !is_mounted && paths::dirname(&target) != "/" {
                self.added.push(Mount {
                    source: pointer.to_owned(),
                    target,
                    read_only: true,
                });
            }
        }
    }

    /// Read-only. Created if it does not exist, because the container could do that otherwise.
    fn add_folder(&mut self, path: &str) -> Result<()> {
        if !self.targets(path).is_empty() {
            std::fs::create_dir_all(path)?;
            self.add(path, true);
        }
        Ok(())
    }

    fn add_file(&mut self, path: &str) -> Result<()> {
        if !self.targets(path).is_empty() {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true).open(path)?;
            self.add(path, true);
        }
        Ok(())
    }

    /// What Git runs and reads in a `.git` folder, or in that of a submodule. Git only reads
    /// `config.worktree` with an extension, which the host can turn on at any time.
    fn git_dir(&mut self, path: &str) -> Result<()> {
        self.add_folder(&format!("{path}/hooks"))?;
        let config = format!("{path}/config");
        if exists(&config) {
            self.add(&config, true);
        }
        self.add_file(&format!("{path}/config.worktree"))
    }

    /// The submodules in a folder, whose names can have slashes, and those of the submodules.
    fn modules(&mut self, folder: &str) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return Ok(());
        };
        let mut folders: Vec<_> = entries
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        folders.sort();
        for module in folders {
            let config = format!("{module}/config");
            if !exists(&config) && !exists(&format!("{module}/HEAD")) {
                self.modules(&module)?;
                continue;
            }
            self.git_dir(&module)?;
            let text = std::fs::read_to_string(&config).unwrap_or_default();
            if let Some(worktree) = config_value(&text, "core", "worktree") {
                let pointer = format!("{}/.git", paths::resolve(&module, &worktree));
                if Path::new(&pointer).is_file() {
                    self.add(&pointer, true);
                }
            }
            self.modules(&format!("{module}/modules"))?;
        }
        Ok(())
    }
}

/// The last value in one of Git's configuration files, without those that it includes. The names
/// are lowercase.
fn config_value(text: &str, section: &str, name: &str) -> Option<String> {
    let mut is_section = false;
    let mut found = None;
    for line in text.lines() {
        let mut line = line.trim();
        if let Some((title, rest)) = line.strip_prefix('[').and_then(|l| l.split_once(']')) {
            is_section = title.trim().to_lowercase() == section;
            line = rest.trim();
        }
        let (key, value) = line.split_once('=').unwrap_or((line, "true"));
        if is_section && key.trim().to_lowercase() == name {
            found = Some(plain_value(value.trim()));
        }
    }
    found
}

/// Without quotes, escapes and comments.
fn plain_value(value: &str) -> String {
    let mut text = String::new();
    let mut quoted = false;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => text.extend(chars.next()),
            '#' | ';' if !quoted => break,
            c => text.push(c),
        }
    }
    text.trim_end().to_owned()
}

/// `containerEnv` entries that turn off what writes to the parts of `.git` that are read-only:
/// automatic gc and maintenance, and that new branches track remote ones. They come after those that `env` already has.
pub fn git_env(env: &Obj) -> Vec<(String, String)> {
    const COUNT: &str = "GIT_CONFIG_COUNT";
    let count = env.get(COUNT).map(to_js_string);
    let mut count: usize = count.and_then(|c| c.trim().parse().ok()).unwrap_or(0);
    let mut entries = Vec::new();
    for (key, value) in [
        ("gc.auto", "0"),
        ("maintenance.auto", "false"),
        ("branch.autoSetupMerge", "false"),
    ] {
        entries.push((format!("GIT_CONFIG_KEY_{count}"), key.to_owned()));
        entries.push((format!("GIT_CONFIG_VALUE_{count}"), value.to_owned()));
        count += 1;
    }
    entries.push((COUNT.to_owned(), count.to_string()));
    entries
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
            read_only: false,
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

    /// A repository `main` with the worktrees `t` and `u`.
    struct Repository {
        root: String,
        _folder: BuildFolder,
    }

    impl Repository {
        fn new() -> Self {
            let folder = BuildFolder::create().unwrap();
            let root = std::fs::canonicalize(&folder.0).unwrap();
            let repository = Repository {
                root: root.to_string_lossy().into_owned(),
                _folder: folder,
            };
            let root = &repository.root;
            for name in ["t", "u"] {
                let git_dir = format!("{root}/main/.git/worktrees/{name}");
                repository.write(&format!("main/.git/worktrees/{name}/commondir"), "../..\n");
                let pointer = format!("{root}/{name}/.git\n");
                repository.write(&format!("main/.git/worktrees/{name}/gitdir"), &pointer);
                repository.write(&format!("{name}/.git"), &format!("gitdir: {git_dir}\n"));
            }
            std::fs::create_dir(format!("{root}/main/.git/hooks")).unwrap();
            for name in ["config", "HEAD", "index"] {
                repository.write(&format!("main/.git/{name}"), "");
            }
            repository
        }

        fn path(&self, path: &str) -> String {
            format!("{}/{path}", self.root)
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.path(path);
            std::fs::create_dir_all(paths::dirname(&path)).unwrap();
            std::fs::write(path, content).unwrap();
        }

        /// The mounts for `t` as `(path, target, read-only)`, with paths of the repository.
        fn of_worktree(&self) -> Vec<(String, String, bool)> {
            let git = self.path("main/.git");
            let mounts = [mount(&self.path("t"), "/workspaces/t"), mount(&git, &git)];
            self.protected("t", &mounts)
        }

        fn protected(&self, folder: &str, mounts: &[Mount]) -> Vec<(String, String, bool)> {
            let protected = protected_mounts(&self.path(folder), mounts).unwrap();
            let short = |path: &str| path.replacen(&format!("{}/", self.root), "", 1);
            let short = |m: Mount| (short(&m.source), short(&m.target), m.read_only);
            protected.into_iter().map(short).collect()
        }
    }

    fn same(path: &str, read_only: bool) -> (String, String, bool) {
        (path.into(), path.into(), read_only)
    }

    #[test]
    fn protects_linked_worktree() {
        let repository = Repository::new();
        let expected = [
            same("main/.git/hooks", true),
            same("main/.git/config", true),
            same("main/.git/config.worktree", true),
            ("t/.git".into(), "/workspaces/t/.git".into(), true),
            same("main/.git/worktrees", true),
            same("main/.git/worktrees/t", false),
            same("main/.git/worktrees/t/commondir", true),
            same("main/.git/worktrees/t/gitdir", true),
            same("main/.git/worktrees/t/config.worktree", true),
            same("t/.git", true), // Where `gitdir` says that it is.
            same("main/.git/HEAD", true),
            same("main/.git/index", true),
        ];
        assert_eq!(repository.of_worktree(), expected);
        // Also from a folder in it.
        std::fs::create_dir(repository.path("t/sub")).unwrap();
        let git = repository.path("main/.git");
        let mounts = [mount(&repository.path("t"), "/w"), mount(&git, &git)];
        assert_eq!(repository.protected("t/sub", &mounts).len(), expected.len());
        // Where nothing of it is in the container, nothing is mounted.
        assert!(repository.protected("t", &[mount("/x", "/y")]).is_empty());
        // Nothing is created in other folders.
        let mounts = [
            mount(&repository.path("t"), "/w"),
            mount(&git, &git),
            mount("/x", &repository.path("t")),
        ];
        assert!(!repository
            .protected("t", &mounts)
            .contains(&same("t/.git", true)));
    }

    #[test]
    fn finds_replaced_files() {
        let repository = Repository::new();
        let mount = |path: &str, rw: bool| json!({"Source": repository.path(path), "RW": rw});
        let mounts = json!([
            mount("main/.git/config", false),
            mount("main/.git/config", false),
            mount("main/.git/hooks", true),
            mount("main/.git/index", false),
            mount("main/.git/worktrees", false),
            mount("t/.git", false),
            mount("t/file", false),
            mount("u/.git", false),
        ]);
        let of = |started| replaced(&repository.path("t"), &mounts, started);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        assert!(of(now.unwrap().as_secs()).is_empty());
        let expected = ["main/.git/config", "main/.git/worktrees", "t/.git"];
        assert_eq!(of(0), expected.map(|path| repository.path(path)));
        // One that is gone.
        std::fs::remove_file(repository.path("t/.git")).unwrap();
        assert!(replaced(&repository.path("t"), &mounts, 0).is_empty()); // Not a worktree anymore.
    }

    #[test]
    fn protects_main_checkout() {
        let repository = Repository::new();
        std::fs::remove_dir_all(repository.path("main/.git/worktrees")).unwrap();
        let mounts = [mount(&repository.path("main"), "/workspaces/main")];
        let expected = ["hooks", "config", "config.worktree", "worktrees"].map(|name| {
            let target = format!("/workspaces/main/.git/{name}");
            (format!("main/.git/{name}"), target, true)
        });
        assert_eq!(repository.protected("main", &mounts), expected);
        assert!(Path::new(&repository.path("main/.git/worktrees")).is_dir());
    }

    #[test]
    fn protects_every_place() {
        let repository = Repository::new();
        // The second one hides a part of the first one.
        let mounts = [
            mount(&repository.root, "/all"),
            mount("/elsewhere", "/all/main/.git/hooks"),
            mount(&repository.path("main"), "/again"),
        ];
        let found = repository.protected("main", &mounts);
        let targets: Vec<_> = found.iter().map(|(_, target, _)| target.as_str()).collect();
        assert!(!targets.contains(&"/all/main/.git/hooks"), "{targets:?}");
        for target in [
            "/again/.git/hooks",
            "/again/.git/config",
            "/all/main/.git/config",
        ] {
            assert!(targets.contains(&target), "{targets:?}");
        }
    }

    #[test]
    fn protects_submodules() {
        let repository = Repository::new();
        let modules = [
            "main/.git/modules/a",
            "main/.git/modules/a/modules/b",
            "main/.git/modules/libs/d",
            "main/.git/worktrees/t/modules/s",
        ];
        for module in modules {
            repository.write(&format!("{module}/config"), "");
            std::fs::create_dir(repository.path(&format!("{module}/hooks"))).unwrap();
        }
        repository.write("main/.git/modules/c/config", "");
        let config = "[core]\n\tbare = false\n\tworktree = ../../../../../../t/s\n";
        repository.write("main/.git/worktrees/t/modules/s/config", config);
        repository.write("t/s/.git", "gitdir: x\n");
        let found = repository.of_worktree();
        for module in modules.iter().chain(&["main/.git/modules/c"]) {
            for name in ["hooks", "config"] {
                let expected = same(&format!("{module}/{name}"), true);
                assert!(found.contains(&expected), "{expected:?}: {found:?}");
            }
        }
        assert!(Path::new(&repository.path("main/.git/modules/c/hooks")).is_dir());
        let pointer = ("t/s/.git".into(), "/workspaces/t/s/.git".into(), true);
        assert!(found.contains(&pointer), "{found:?}");
    }

    #[test]
    fn protects_submodule_as_workspace() {
        let repository = Repository::new();
        repository.write("main/.git/modules/m/config", "");
        repository.write("main/m/.git", "gitdir: ../.git/modules/m\n");
        let mounts = [mount(&repository.path("main"), "/w")];
        let found = repository.protected("main/m", &mounts);
        let expected = [
            "main/.git/modules/m/hooks",
            "main/.git/modules/m/config",
            "main/.git/modules/m/config.worktree",
            "main/m/.git",
        ];
        let paths: Vec<_> = found.iter().map(|(path, _, _)| path.as_str()).collect();
        assert_eq!(paths[..4], expected);
    }

    #[test]
    fn creates_missing_hooks_folder() {
        let repository = Repository::new();
        let hooks = repository.path("main/.git/hooks");
        std::fs::remove_dir(&hooks).unwrap();
        assert_eq!(repository.of_worktree()[0], same("main/.git/hooks", true));
        assert!(Path::new(&hooks).is_dir());
    }

    #[test]
    fn protects_worktree_config() {
        let repository = Repository::new();
        // Also while the extension is off, as the host can turn it on later.
        repository.write("main/.git/worktrees/t/config.worktree", "[a]\n");
        let found = repository.of_worktree();
        for (path, content) in [
            ("main/.git/config.worktree", ""),
            ("main/.git/worktrees/t/config.worktree", "[a]\n"),
        ] {
            assert!(found.contains(&same(path, true)), "{found:?}");
            let text = std::fs::read_to_string(repository.path(path)).unwrap();
            assert_eq!(text, content);
        }
    }

    #[test]
    fn skips_missing_head_and_index() {
        let repository = Repository::new();
        let index = repository.path("main/.git/index");
        std::fs::remove_file(&index).unwrap();
        let found = repository.of_worktree();
        assert!(found.contains(&same("main/.git/HEAD", true)));
        assert!(!found.iter().any(|(path, _, _)| path == "main/.git/index"));
        assert!(!Path::new(&index).exists());
    }

    #[test]
    fn readonly_args() {
        let mut mount = mount("/a", "/b");
        assert_eq!(mount.arg(), "type=bind,source=/a,target=/b");
        mount.read_only = true;
        assert_eq!(mount.arg(), "type=bind,source=/a,target=/b,readonly");
    }

    #[test]
    fn reads_config() {
        let text = "[core]\n\tworktree = ../a b # c\n[Extensions \"x\"]\nworktreeConfig = true\n[Extensions]\n  WorktreeConfig\n";
        assert_eq!(
            config_value(text, "core", "worktree").as_deref(),
            Some("../a b")
        );
        assert_eq!(
            config_value(text, "extensions", "worktreeconfig").as_deref(),
            Some("true")
        );
        assert_eq!(
            config_value("[core]\nworktree = \"/a;b\"", "core", "worktree").as_deref(),
            Some("/a;b")
        );
        assert_eq!(
            config_value("[core] bare = false", "core", "bare").as_deref(),
            Some("false")
        );
        assert_eq!(config_value("[a]\nworktree = b", "core", "worktree"), None);
    }

    #[test]
    fn git_env_disables_auto_gc_and_tracking() {
        let env = |json: Value| git_env(json.as_object().unwrap());
        let entries = |entries: &[(&str, &str)]| -> Vec<(String, String)> {
            let owned = entries.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            owned.collect()
        };
        let expected = entries(&[
            ("GIT_CONFIG_KEY_0", "gc.auto"),
            ("GIT_CONFIG_VALUE_0", "0"),
            ("GIT_CONFIG_KEY_1", "maintenance.auto"),
            ("GIT_CONFIG_VALUE_1", "false"),
            ("GIT_CONFIG_KEY_2", "branch.autoSetupMerge"),
            ("GIT_CONFIG_VALUE_2", "false"),
            ("GIT_CONFIG_COUNT", "3"),
        ]);
        assert_eq!(env(json!({})), expected);
        for count in [json!("1"), json!(1)] {
            let after = env(json!({"GIT_CONFIG_COUNT": count}));
            assert_eq!(after[0].0, "GIT_CONFIG_KEY_1");
            assert_eq!(after[2].0, "GIT_CONFIG_KEY_2");
            assert_eq!(after[6], ("GIT_CONFIG_COUNT".into(), "4".into()));
        }
    }
}
