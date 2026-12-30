//! What there is of tasks, which only their labels tell.

use super::{Task, TASK_LABEL, WORKSPACE_LABEL};
use crate::compose::PROJECT_LABEL;
use crate::docker::{self, Docker, HOST_FOLDER_LABEL};
use crate::error::{Error, Result};
use crate::log::Level;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Running,
    Paused,
    /// Only some containers are running.
    Partial,
    /// Nothing ever started.
    Created,
    /// There are only volumes or networks.
    Incomplete,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Paused => "paused",
            Status::Partial => "partial",
            Status::Created => "created",
            Status::Incomplete => "incomplete",
        }
    }
}

pub struct TaskState {
    pub id: String,
    pub name: String,
    pub workspace: String,
    pub workspace_exists: bool,
    pub config: String,
    pub compose_project: Option<String>,
    pub status: Status,
    pub containers: Vec<Value>,
    pub created: String,
    /// In seconds since 1970, if nothing is running.
    pub stopped_since: Option<u64>,
}

fn label<'a>(container: &'a Value, name: &str) -> Option<&'a str> {
    let label = container["Config"]["Labels"][name].as_str();
    label.filter(|l| !l.is_empty())
}

/// All tasks, latest first, and then those that have no containers.
pub fn list(docker: &Docker) -> Result<Vec<TaskState>> {
    const ATTEMPTS: u32 = 3;
    for _ in 1..ATTEMPTS {
        // Others can remove something at any time, which then can't be inspected.
        if let Ok(tasks) = find(docker) {
            return Ok(tasks);
        }
    }
    find(docker)
}

fn find(docker: &Docker) -> Result<Vec<TaskState>> {
    // Containers from the images of a task also have its ID, but not the other label.
    let labels = [TASK_LABEL.to_owned(), WORKSPACE_LABEL.to_owned()];
    let mut tasks = group(docker.containers(&labels)?);
    let filters = labels.map(|l| format!("label={l}"));
    let mut others = Vec::new();
    for kind in ["volume", "network"] {
        let list = [kind, "ls", "--filter", &filters[0], "--filter", &filters[1]];
        let names = docker.capture(&[&list[..], &["--format", "{{.Name}}"]].concat())?;
        let names: Vec<_> = names.lines().filter(|n| !n.is_empty()).collect();
        if !names.is_empty() {
            let details = docker.capture(&[&[kind, "inspect"], &names[..]].concat())?;
            let details: Vec<Value> = serde_json::from_str(&details)
                .map_err(|e| Error::new(format!("Unexpected output of Docker: {e}")))?;
            others.extend(details);
        }
    }
    add_incomplete(&mut tasks, &others);
    Ok(tasks)
}

/// Adds the tasks that only volumes or networks are left of.
fn add_incomplete(tasks: &mut Vec<TaskState>, others: &[Value]) {
    let known = tasks.len();
    for other in others {
        // Podman has other names for these entries.
        let get = |names: [&str; 2]| names.map(|n| &other[n]).into_iter().find(|v| !v.is_null());
        let Some(task) = get(["Labels", "labels"]).and_then(Task::from_labels) else {
            continue;
        };
        let created = get(["CreatedAt", "Created"]).or_else(|| other.get("created"));
        let created = created.and_then(Value::as_str).unwrap_or("").to_owned();
        match tasks.iter_mut().position(|t| t.id == task.id) {
            Some(i) if i < known => {}
            Some(i) => tasks[i].created = created.min(std::mem::take(&mut tasks[i].created)),
            None => tasks.push(TaskState {
                name: task.name(),
                workspace_exists: folder_exists(&task.workspace),
                compose_project: None,
                created,
                stopped_since: None,
                status: Status::Incomplete,
                containers: Vec::new(),
                id: task.id,
                workspace: task.workspace,
                config: task.config,
            }),
        }
    }
}

fn group(containers: Vec<Value>) -> Vec<TaskState> {
    let mut groups: Vec<(Task, Vec<Value>)> = Vec::new();
    for container in containers {
        let Some(task) = Task::from_labels(&container["Config"]["Labels"]) else {
            continue;
        };
        match groups.iter_mut().find(|(t, _)| t.id == task.id) {
            Some((_, containers)) => containers.push(container),
            None => groups.push((task, vec![container])),
        }
    }
    let state = |(task, containers): (Task, Vec<Value>)| {
        let status = status(&containers);
        let created = containers.iter().filter_map(|c| c["Created"].as_str());
        let project = containers.iter().find_map(|c| label(c, PROJECT_LABEL));
        TaskState {
            name: task.name(),
            workspace_exists: folder_exists(&task.workspace),
            compose_project: project.map(str::to_owned),
            created: created.min().unwrap_or("").to_owned(),
            stopped_since: stopped_since(status, &containers),
            status,
            containers,
            id: task.id,
            workspace: task.workspace,
            config: task.config,
        }
    };
    groups.into_iter().map(state).collect()
}

pub fn status(containers: &[Value]) -> Status {
    let is = |container: &Value, statuses: &[&str]| {
        let status = container["State"]["Status"].as_str().unwrap_or("");
        statuses.contains(&status)
    };
    // `paused` is what `docker pause` does, which keeps the processes.
    let is_running = |c: &Value| is(c, &["running", "restarting", "paused"]);
    let running = containers.iter().filter(|c| is_running(c)).count();
    if running == containers.len() {
        Status::Running
    } else if running > 0 {
        Status::Partial
    } else if containers.iter().all(|c| is(c, &["created"])) {
        Status::Created
    } else {
        Status::Paused
    }
}

/// When the last container ended.
fn stopped_since(status: Status, containers: &[Value]) -> Option<u64> {
    let times = containers.iter();
    let times = times.filter_map(|c| parse_time(c["State"]["FinishedAt"].as_str()?));
    times.max().filter(|_| status == Status::Paused)
}

/// The seconds since 1970 of a time like `2026-12-30T10:00:00.123Z`, if it is after that.
pub fn parse_time(text: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let time = number(11..13)? * 3600 + number(14..16)? * 60 + number(17..19)?;
    let zone = text[19..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.split_at_checked(1)? {
        ("Z", "") => 0,
        (sign @ ("+" | "-"), zone) => {
            let (hours, minutes) = zone.split_once(':')?;
            let offset = hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60;
            offset * if sign == "+" { 1 } else { -1 }
        }
        _ => return None,
    };
    // Days since 0000-03-01, so that leap days are at the end of a year.
    let year = if month <= 2 { year - 1 } else { year };
    let days = year * 365 + year / 4 - year / 100 + year / 400;
    let days = days + (153 * ((month + 9) % 12) + 2) / 5 + day - 1 - 719_468;
    u64::try_from(days * 86400 + time - offset).ok()
}

/// Whether a folder is there. Also if that is unknown, for example because its drive is not
/// mounted.
fn folder_exists(path: &str) -> bool {
    let path = Path::new(path);
    if path.try_exists().unwrap_or(true) {
        return true;
    }
    let mut parents = path.ancestors().skip(1);
    let existing = parents.find(|p| p.try_exists().unwrap_or(true));
    let existing = existing.unwrap_or(Path::new("/"));
    let drives = ["/", "/Volumes", "/mnt", "/media", "/run/media"].map(Path::new);
    let is_of_user = |p: &Path| drives[3..].iter().any(|d| p.parent() == Some(d));
    drives.contains(&existing) || is_of_user(existing)
}

#[derive(Debug, PartialEq)]
pub enum GcReason {
    WorktreeGone,
    /// For this many days.
    StoppedFor(u64),
}

impl GcReason {
    pub fn name(&self) -> &'static str {
        match self {
            GcReason::WorktreeGone => "worktree-gone",
            GcReason::StoppedFor(_) => "stopped",
        }
    }
}

/// The IDs of the tasks to remove.
pub fn gc_candidates(
    tasks: &[TaskState],
    now: SystemTime,
    stopped_days: u64,
) -> Vec<(String, GcReason)> {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let reason = |task: &TaskState| {
        if !task.workspace_exists {
            return Some(GcReason::WorktreeGone);
        }
        let since = task.stopped_since.filter(|_| task.status == Status::Paused);
        let days = now.as_secs().checked_sub(since?)? / 86400;
        (days >= stopped_days).then_some(GcReason::StoppedFor(days))
    };
    let picked = tasks
        .iter()
        .filter_map(|t| Some((t.id.clone(), reason(t)?)));
    picked.collect()
}

#[derive(Debug, Default)]
pub struct Removed {
    pub containers: Vec<String>,
    pub volumes: Vec<String>,
    pub networks: Vec<String>,
    pub images: Vec<String>,
}

impl Removed {
    pub fn is_empty(&self) -> bool {
        let all = [
            &self.containers,
            &self.volumes,
            &self.networks,
            &self.images,
        ];
        all.iter().all(|list| list.is_empty())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "containers": self.containers,
            "volumes": self.volumes,
            "networks": self.networks,
            "images": self.images,
        })
    }
}

/// Whether it could be the ID of a task. An empty one would match other labels.
pub fn is_id(text: &str) -> bool {
    text.len() == 12 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether we named the image. Others can be built from ours, and then have their labels.
fn is_own_image(name: &str, task_id: &str) -> bool {
    name.contains(&format!("-{}", &task_id[..8]))
}

/// Removes everything with the label of the task, and nothing else. In particular, Docker Compose
/// is not used, because it goes by the names of projects. The caller has the lock of the task.
pub fn remove(docker: &Docker, task_id: &str) -> Result<Removed> {
    if !is_id(task_id) {
        return Err(Error::new(format!("Not the ID of a task: '{task_id}'")));
    }
    let id_label = format!("{TASK_LABEL}={task_id}");
    let containers = docker.containers(&[id_label.clone(), WORKSPACE_LABEL.to_owned()])?;
    let mut projects: Vec<_> = containers
        .iter()
        .filter_map(|c| label(c, PROJECT_LABEL))
        .collect();
    projects.dedup();
    for project in projects {
        let all = docker.containers(&[format!("{PROJECT_LABEL}={project}")])?;
        let is_other = |c: &&Value| label(c, TASK_LABEL) != Some(task_id);
        if let Some(other) = all.iter().find(is_other) {
            let folder = label(other, HOST_FOLDER_LABEL).or_else(|| other["Name"].as_str());
            return Err(docker::owner_error(project, folder.unwrap_or("")));
        }
    }

    let mut removed = Removed::default();
    let ids: Vec<_> = containers
        .iter()
        .map(|c| docker::id(c).to_owned())
        .collect();
    if !ids.is_empty() {
        // Only the volumes without a name. All at once, because they can depend on each other.
        let args = ["rm", "-f", "-v"].map(str::to_owned);
        docker.capture(&[&args[..], &ids].concat())?;
        removed.containers = ids;
    }

    let filter = format!("label={id_label}");
    let mut failed = Vec::new();
    for (kind, list) in [
        ("volume", &mut removed.volumes),
        ("network", &mut removed.networks),
    ] {
        let found = docker.capture(&[kind, "ls", "--filter", &filter, "--format", "{{.Name}}"])?;
        for name in found.lines().filter(|n| !n.is_empty()) {
            match docker.capture(&[kind, "rm", name]) {
                Ok(_) => list.push(name.to_owned()),
                Err(e) => failed.push(format!("{kind} {name}: {}", e.output.trim())),
            }
        }
    }

    let format = "{{.Repository}}:{{.Tag}}";
    let found = docker.capture(&["images", "--filter", &filter, "--format", format])?;
    for image in found.lines().filter(|name| is_own_image(name, task_id)) {
        match docker.capture(&["rmi", image]) {
            Ok(_) => removed.images.push(image.to_owned()),
            Err(e) => {
                let text = format!("Failed to remove image {image}: {}", e.output.trim());
                docker.log.write(&text, Level::Warning);
            }
        }
    }
    if !failed.is_empty() {
        let text = format!("Failed to remove {}", failed.join("; "));
        return Err(Error::described(text));
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn container(status: &str) -> Value {
        json!({"State": {"Status": status}})
    }

    #[test]
    fn statuses() {
        let of = |statuses: &[&str]| {
            let containers: Vec<_> = statuses.iter().map(|s| container(s)).collect();
            status(&containers)
        };
        assert_eq!(of(&["running", "running"]), Status::Running);
        assert_eq!(of(&["exited", "exited"]), Status::Paused);
        assert_eq!(of(&["exited", "created"]), Status::Paused);
        assert_eq!(of(&["running", "exited"]), Status::Partial);
        assert_eq!(of(&["created", "created"]), Status::Created);
        assert_eq!(of(&["paused"]), Status::Running);
    }

    fn task(id: &str, status: Status, days: Option<u64>, workspace_exists: bool) -> TaskState {
        TaskState {
            id: id.into(),
            name: id.into(),
            workspace: format!("/w/{id}"),
            workspace_exists,
            config: String::new(),
            compose_project: None,
            status,
            containers: Vec::new(),
            created: String::new(),
            stopped_since: days.map(|d| NOW - d * 86400 - 60),
        }
    }

    fn pick(tasks: &[TaskState], days: u64) -> Vec<(String, GcReason)> {
        let now = UNIX_EPOCH + Duration::from_secs(NOW);
        gc_candidates(tasks, now, days)
    }

    #[test]
    fn gc_picks() {
        let tasks = [
            task("a", Status::Paused, Some(1), false),
            task("b", Status::Paused, Some(10), true),
            task("c", Status::Paused, Some(1), true),
            task("d", Status::Running, None, false),
        ];
        let expected = [
            ("a".to_owned(), GcReason::WorktreeGone),
            ("b".to_owned(), GcReason::StoppedFor(10)),
            ("d".to_owned(), GcReason::WorktreeGone),
        ];
        assert_eq!(pick(&tasks, 7), expected);
    }

    #[test]
    fn gc_never_running() {
        let tasks = [
            task("a", Status::Running, None, true),
            task("b", Status::Partial, Some(100), true),
            task("c", Status::Paused, None, true), // Nobody knows for how long.
            task("d", Status::Paused, Some(0), true),
        ];
        assert_eq!(pick(&tasks, 0), [("d".to_owned(), GcReason::StoppedFor(0))]);
    }

    #[test]
    fn groups_containers() {
        let container = |id: &str, project: &str, state: Value, created: &str| {
            json!({"Config": {"Labels": {
                "dev.dcforge.task": id, "dev.dcforge.task.workspace": format!("/none-{id}/w"),
                "dev.dcforge.task.config": "/c", "dev.dcforge.task.repo": "r",
                "com.docker.compose.project": project,
            }}, "State": state, "Created": created})
        };
        let exited = |time: &str| json!({"Status": "exited", "FinishedAt": time});
        let tasks = group(vec![
            container("b", "p", exited("2026-12-30T10:00:00.5Z"), "2026-12-02"),
            container("a", "", json!({"Status": "running"}), "2026-12-03"),
            container("b", "p", exited("2026-12-30T12:00:00Z"), "2026-12-01"),
        ]);
        let short: Vec<_> = tasks.iter().map(|t| (&*t.id, &*t.name, t.status)).collect();
        assert_eq!(
            short,
            [("b", "r/w", Status::Paused), ("a", "r/w", Status::Running)]
        );
        assert_eq!(tasks[0].compose_project.as_deref(), Some("p"));
        assert_eq!(tasks[0].created, "2026-12-01");
        assert_eq!(tasks[0].stopped_since, parse_time("2026-12-30T12:00:00Z"));
        assert_eq!(
            (&tasks[1].compose_project, tasks[1].stopped_since),
            (&None, None)
        );
    }

    #[test]
    fn finds_tasks_without_containers() {
        let labels = |id: &str| {
            json!({"dev.dcforge.task": id, "dev.dcforge.task.workspace": format!("/none-{id}/w"),
                "dev.dcforge.task.config": "/c", "dev.dcforge.task.repo": "r"})
        };
        let mut tasks = vec![task("a", Status::Paused, Some(1), true)];
        let others = [
            json!({"Labels": labels("a"), "CreatedAt": "2026-12-01"}),
            json!({"Labels": labels("b"), "CreatedAt": "2026-12-03"}),
            json!({"labels": labels("b"), "created": "2026-12-02"}),
            json!({"Labels": null}),
        ];
        add_incomplete(&mut tasks, &others);
        let short: Vec<_> = tasks
            .iter()
            .map(|t| (&*t.id, t.status, &*t.created))
            .collect();
        assert_eq!(
            short,
            [
                ("a", Status::Paused, ""),
                ("b", Status::Incomplete, "2026-12-02")
            ]
        );
        assert_eq!(tasks[0].stopped_since, Some(NOW - 86460));
        // Only if the folder is gone.
        tasks[1].workspace_exists = true;
        assert!(pick(&tasks[1..], 0).is_empty());
        tasks[1].workspace_exists = false;
        assert_eq!(pick(&tasks[1..], 0).len(), 1);
    }

    #[test]
    fn parses_times() {
        assert_eq!(parse_time("1970-01-02T00:00:01Z"), Some(86401));
        assert_eq!(
            parse_time("2026-12-30T13:45:07.123456789Z"),
            Some(1_798_638_307)
        );
        assert_eq!(
            parse_time("2026-12-30T21:45:07.1+08:00"),
            Some(1_798_638_307)
        );
        assert_eq!(parse_time("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(parse_time("0001-01-01T00:00:00Z"), None);
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("yesterday, or so, maybe"), None);
    }

    #[test]
    fn missing_folders() {
        let folder = crate::build::BuildFolder::create().unwrap();
        let folder = folder.0.to_string_lossy();
        assert!(folder_exists(&folder));
        assert!(!folder_exists(&format!("{folder}/a/b")));
        // The drive could only be missing now.
        assert!(folder_exists("/Volumes/dcforge-none/a"));
        assert!(folder_exists("/media/dcforge-none/drive/a"));
        assert!(folder_exists("/dcforge-none/a"));
    }

    #[test]
    fn own_images() {
        let id = "0123456789ab";
        for name in [
            "vsc-w-aa-0123456789ab",
            "vsc-w-aa-0123456789ab-uid",
            "app-01234567",
            "r-w-01234567-db",
            "localhost/app-01234567",
        ] {
            assert!(is_own_image(name, id), "{name}");
        }
        for name in ["mine", "<none>", "vsc-w-aa", "app-0123456"] {
            assert!(!is_own_image(name, id), "{name}");
        }
    }
}
