//! The Compose file for what is different in a task.

use super::{ports, Task};
use crate::compose::quoted;
use crate::js::{get_str, to_js_string, Obj};
use serde_json::Value;

/// The beginning of the names of the generated files, before the ID of the task.
pub const FILE_PREFIX: &str = "docker-compose.devcontainer.task";

pub struct TaskOverride {
    /// Empty if nothing is different.
    pub content: String,
    pub warnings: Vec<String>,
}

/// What a task changes in the project's files, from the output of `docker compose config`.
pub fn task_override(
    resolved: &Obj,
    version_prefix: &str,
    _task: &Task,
    rewrite_ports: bool,
) -> TaskOverride {
    let mut warnings = Vec::new();
    let mut services = String::new();
    for (name, service) in entries(resolved, "services") {
        let mut text = String::new();
        let ports = if rewrite_ports {
            local_ports(service)
        } else {
            Vec::new()
        };
        if !ports.is_empty() && get_str(service, "network_mode") == Some("host") {
            warnings.push(format!("The service '{name}' uses the network of the host, so its ports can't be made local and may conflict with other tasks."));
        } else if !ports.is_empty() {
            // Lists are combined otherwise.
            text += "    ports: !override\n";
            for port in ports {
                text += &format!("      - {}\n", quoted(&port));
            }
        }
        if !text.is_empty() {
            services += &format!("  {}:\n{text}", quoted(name));
        }
    }
    let content = if services.is_empty() {
        String::new()
    } else {
        format!("{version_prefix}services:\n{services}")
    };
    TaskOverride { content, warnings }
}

/// The objects in a section of the file.
fn entries<'a>(resolved: &'a Obj, section: &str) -> impl Iterator<Item = (&'a String, &'a Obj)> {
    let section = resolved.get(section).and_then(Value::as_object);
    let entries = section.into_iter().flatten();
    entries.filter_map(|(name, value)| Some((name, value.as_object()?)))
}

fn local_ports(service: &Obj) -> Vec<String> {
    let ports = service.get("ports").and_then(Value::as_array);
    let mut found = Vec::new();
    for port in ports.into_iter().flatten() {
        let spec = match port {
            Value::Object(port) => {
                let target = port.get("target").map(to_js_string).unwrap_or_default();
                format!("{target}/{}", get_str(port, "protocol").unwrap_or("tcp"))
            }
            port => to_js_string(port),
        };
        let spec = ports::local_publish(&spec);
        if !found.contains(&spec) {
            found.push(spec);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task() -> Task {
        Task {
            id: "0123456789ab".into(),
            repo: "app".into(),
            worktree: "fix".into(),
            workspace: "/w/fix".into(),
            config: "/w/fix/.devcontainer/devcontainer.json".into(),
        }
    }

    fn override_of(resolved: serde_json::Value) -> TaskOverride {
        task_override(resolved.as_object().unwrap(), "", &task(), true)
    }

    #[test]
    fn compose_ports_override() {
        let port =
            json!({"target": 5432, "published": "5432", "protocol": "tcp", "host_ip": "0.0.0.0"});
        let again = json!({"target": 5432, "published": "5433", "protocol": "tcp"});
        let resolved =
            json!({"services": {"db": {"ports": [port, again, "80:81/udp"]}, "app": {}}});
        let made = override_of(resolved);
        let expected = "  'db':\n    ports: !override\n      - '127.0.0.1::5432/tcp'\n      - '127.0.0.1::81/udp'\n";
        assert!(made.content.contains(expected), "{}", made.content);
        assert!(
            !made.content.contains("'app':\n    ports"),
            "{}",
            made.content
        );
        assert!(made.warnings.is_empty());
    }

    #[test]
    fn skips_host_network_services() {
        let port = json!({"target": 80, "published": "80"});
        let made =
            override_of(json!({"services": {"web": {"network_mode": "host", "ports": [port]}}}));
        assert!(!made.content.contains("ports"), "{}", made.content);
        assert_eq!(made.warnings, ["The service 'web' uses the network of the host, so its ports can't be made local and may conflict with other tasks."]);
    }
}
