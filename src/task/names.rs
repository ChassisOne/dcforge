//! Names that are the same for every task in its configuration, but have to be unique.

use super::volumes::{is_volume_name, prefix_mount_text, volume_of_mount_text};
use super::Task;

/// The changed arguments for `docker run`.
#[derive(Default)]
pub struct RunArgs {
    pub args: Vec<String>,
    /// The volumes of the task to create before.
    pub volumes: Vec<String>,
    /// The volumes to create before that tasks share.
    pub shared: Vec<String>,
    /// The value of `--volume-driver`.
    pub driver: Option<String>,
    pub warnings: Vec<String>,
}

impl RunArgs {
    fn add_volume(&mut self, name: String, shared: &[String]) {
        let list = if shared.contains(&name) {
            &mut self.shared
        } else {
            &mut self.volumes
        };
        if !list.contains(&name) {
            list.push(name);
        }
    }

    fn rewrite(&mut self, option: &str, value: &str, task: &Task, shared: &[String]) -> String {
        match option {
            "--name" => {
                let name = task_container_name(task, value);
                self.warnings.push(format!("Task mode names the container '{name}' instead of '{value}', so that tasks do not share one."));
                name
            }
            "--mount" => {
                let mount = prefix_mount_text(value, &task.volume_prefix(), shared);
                if let Some(name) = volume_of_mount_text(&mount) {
                    self.add_volume(name, shared);
                }
                mount
            }
            "-v" | "--volume" => {
                let named = value.split_once(':').filter(|(s, _)| is_volume_name(s));
                let Some((source, rest)) = named else {
                    return value.to_owned(); // A path, or without a name.
                };
                let name = if shared.iter().any(|s| s == source) {
                    source.to_owned()
                } else {
                    task_volume_name(task, source)
                };
                let volume = format!("{name}:{rest}");
                self.add_volume(name, shared);
                volume
            }
            _ => {
                self.driver = Some(value.to_owned());
                value.to_owned()
            }
        }
    }
}

/// Changes the name of the container, and those of volumes in `-v`, `--volume` and `--mount`.
pub fn rewrite_run_args(args: &[String], task: &Task, shared: &[String]) -> RunArgs {
    const OPTIONS: [&str; 5] = ["--name", "--mount", "--volume", "--volume-driver", "-v"];
    let mut made = RunArgs::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if OPTIONS.contains(&arg.as_str()) {
            made.args.push(arg.clone());
            if let Some(value) = rest.next() {
                let value = made.rewrite(arg, value, task, shared);
                made.args.push(value);
            }
            continue;
        }
        let with_value = OPTIONS.iter().find_map(|option| {
            let value = arg.strip_prefix(option)?;
            let value = match value.strip_prefix('=') {
                None if *option != "-v" => return None,
                None => return Some((*option, "", value)),
                Some(value) => value,
            };
            Some((*option, "=", value))
        });
        let arg = match with_value {
            Some((option, separator, value)) => {
                let value = made.rewrite(option, value, task, shared);
                format!("{option}{separator}{value}")
            }
            None => arg.clone(),
        };
        made.args.push(arg);
    }
    made
}

/// Whether the name of a volume or network is written in the file. Compose names the others
/// after the project.
pub fn is_fixed_name(key: &str, name: &str, project: &str) -> bool {
    name != format!("{project}_{key}")
}

pub fn task_volume_name(task: &Task, name: &str) -> String {
    format!("{}{name}", task.volume_prefix())
}

pub fn task_container_name(task: &Task, name: &str) -> String {
    format!("{name}-{}", task.short_id())
}

/// The name for the image that a service builds.
pub fn task_image_name(task: &Task, image: &str) -> String {
    let last = image.rfind('/').map_or(0, |i| i + 1);
    let end = image[last..]
        .find([':', '@'])
        .map_or(image.len(), |i| last + i);
    format!("{}-{}{}", &image[..end], task.short_id(), &image[end..])
}

#[cfg(test)]
mod tests {
    use super::super::compose::tests::task;
    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rewrites_run_args_names() {
        #[rustfmt::skip]
        let from = args(&[
            "--name", "web", "-v", "cache:/c", "-v", "/host:/h", "--volume=npm:/n", "-v", "/anon",
            "--mount", "type=volume,source=data,target=/d", "--mount", "src=m2,dst=/m",
            "--mount", "type=bind,source=/x,target=/x", "--network", "shared-net", "-vcache:/c2:ro",
            "--volume-driver", "local",
        ]);
        #[rustfmt::skip]
        let to = args(&[
            "--name", "web-01234567", "-v", "dcforge-0123456789ab-cache:/c", "-v", "/host:/h",
            "--volume=npm:/n", "-v", "/anon",
            "--mount", "type=volume,source=dcforge-0123456789ab-data,target=/d",
            "--mount", "src=dcforge-0123456789ab-m2,dst=/m",
            "--mount", "type=bind,source=/x,target=/x", "--network", "shared-net",
            "-vdcforge-0123456789ab-cache:/c2:ro", "--volume-driver", "local",
        ]);
        let made = rewrite_run_args(&from, &task(), &args(&["npm"]));
        assert_eq!(made.args, to);
        let volumes = ["cache", "data", "m2"].map(|v| format!("dcforge-0123456789ab-{v}"));
        assert_eq!(made.volumes, volumes);
        assert_eq!(made.shared, ["npm"]);
        assert_eq!(made.driver.as_deref(), Some("local"));
        let warning = "Task mode names the container 'web-01234567' instead of 'web', so that tasks do not share one.";
        assert_eq!(made.warnings, [warning]);
    }

    #[test]
    fn rewrites_name_equals() {
        let made = rewrite_run_args(&args(&["--name=web"]), &task(), &[]);
        assert_eq!(made.args, ["--name=web-01234567"]);
    }

    #[test]
    fn detects_fixed_names() {
        assert!(!is_fixed_name("v1", "tproj_v1", "tproj"));
        assert!(is_fixed_name("v2", "global-v2", "tproj"));
    }

    #[test]
    fn renames_images() {
        let task = task();
        for (from, to) in [
            ("myapp:dev", "myapp-01234567:dev"),
            ("myapp", "myapp-01234567"),
            ("localhost:5000/a/myapp", "localhost:5000/a/myapp-01234567"),
            ("localhost:5000/myapp:1", "localhost:5000/myapp-01234567:1"),
        ] {
            assert_eq!(task_image_name(&task, from), to);
        }
    }
}
