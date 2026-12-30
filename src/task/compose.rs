//! The Compose file for what is different in a task.

use super::{names, ports, Task};
use crate::compose::quoted;
use crate::js::{get_str, get_truthy, str_list, to_js_string, Obj};
use serde_json::Value;

/// The beginning of the names of the generated files, before the ID of the task.
pub const FILE_PREFIX: &str = "docker-compose.devcontainer.task";

pub struct Options<'a> {
    pub task: &'a Task,
    /// The service of the dev container.
    pub dev_service: &'a str,
    pub rewrite_ports: bool,
    /// The names of volumes that tasks share.
    pub shared: &'a [String],
}

#[derive(Default)]
pub struct TaskOverride {
    pub content: String,
    pub warnings: Vec<String>,
    /// The volumes to create before that tasks share.
    pub shared_volumes: Vec<String>,
    /// The services with other names for their images.
    pub images: Vec<(String, String)>,
}

/// What a task changes in the project's files, from the output of `docker compose config` with the
/// name of the task's project.
pub fn task_override(resolved: &Obj, version_prefix: &str, options: &Options) -> TaskOverride {
    let mut made = TaskOverride::default();
    let services = services(resolved, options, &mut made);
    let volumes = volumes(resolved, options, &mut made);
    let networks = networks(resolved, options);
    let mut sections = Vec::new();
    for (name, content) in [
        ("services", services),
        ("volumes", volumes),
        ("networks", networks),
    ] {
        if !content.is_empty() {
            sections.push(format!("{name}:\n{content}"));
        }
    }
    made.content = format!("{version_prefix}{}", sections.concat());
    made
}

/// A list of labels for everything of the task.
fn label_list(task: &Task, indent: &str) -> String {
    let labels = std::iter::once(task.id_label()).chain(task.extra_labels());
    list("labels", "", labels, indent)
}

fn list(key: &str, tag: &str, values: impl IntoIterator<Item = String>, indent: &str) -> String {
    let mut text = format!("{indent}{key}:{tag}\n");
    for value in values {
        text += &format!("{indent}  - {}\n", quoted(&value));
    }
    text
}

fn is_external(entry: Option<&Value>) -> bool {
    let entry = entry.and_then(Value::as_object);
    entry.is_some_and(|e| get_truthy(e, "external").is_some())
}

fn services(resolved: &Obj, options: &Options, made: &mut TaskOverride) -> String {
    let task = options.task;
    let entries = || entries(resolved, "services");
    let named = entries().filter_map(|(s, o)| Some((get_str(o, "container_name")?, s.as_str())));
    let named: Vec<(&str, &str)> = named.collect();
    let built = entries().filter(|(_, service)| get_truthy(service, "build").is_some());
    let built: Vec<_> = built.filter_map(|(_, s)| get_str(s, "image")).collect();
    let mut services = String::new();
    for (name, service) in entries() {
        let mut text = String::new();
        let mode = get_str(service, "network_mode");
        if let Some(old) = get_str(service, "container_name") {
            text += "    container_name: !reset null\n";
            text += &aliases(resolved, name, service, old, made);
        }
        // These would not find the container anymore.
        for key in ["network_mode", "pid", "ipc"] {
            if let Some(service) = get_str(service, key).and_then(|v| renamed(v, &named)) {
                let value = quoted(&format!("service:{service}"));
                text += &format!("    {key}: {value}\n");
            }
        }
        let sources = str_list(service.get("volumes_from"));
        if sources.iter().any(|s| renamed(s, &named).is_some()) {
            let rename = |s: &String| renamed(s, &named).unwrap_or_else(|| s.clone());
            text += &list(
                "volumes_from",
                " !override",
                sources.iter().map(rename),
                "    ",
            );
        }
        let ports = local_ports(service);
        if options.rewrite_ports && !ports.is_empty() {
            if mode == Some("host") {
                made.warnings.push(format!("The service '{name}' uses the network of the host, so its ports can't be made local and may conflict with other tasks."));
            } else {
                // Lists are combined otherwise.
                text += &list("ports", " !override", ports, "    ");
            }
        }
        let is_built = get_truthy(service, "build").is_some();
        let image = get_str(service, "image").filter(|image| {
            // Others can use the image that one of them builds.
            is_built || (built.contains(image) && name != options.dev_service)
        });
        if let Some(image) = image {
            let image = names::task_image_name(task, image);
            text += &format!("    image: {}\n", quoted(&image));
            made.images.push((name.clone(), image));
        }
        if is_built {
            // Only the ID, because containers also have the labels of their image.
            text += "    build:\n";
            text += &list("labels", "", [task.id_label()], "      ");
        }
        text += &label_list(task, "    ");
        services += &format!("  {}:\n{text}", quoted(name));
    }
    services
}

/// The value for the service if it is `container:<name>` with the old name of one.
fn renamed(value: &str, named: &[(&str, &str)]) -> Option<String> {
    let container = value.strip_prefix("container:")?;
    let (container, mode) = match container.split_once(':') {
        Some((container, mode)) => (container, format!(":{mode}")),
        None => (container, String::new()),
    };
    let (_, service) = named.iter().find(|(name, _)| *name == container)?;
    Some(format!("{service}{mode}"))
}

/// The old name of the container as an alias in its networks, but not in those of other projects.
fn aliases(
    resolved: &Obj,
    name: &str,
    service: &Obj,
    old: &str,
    made: &mut TaskOverride,
) -> String {
    if get_str(service, "network_mode").is_some() {
        made.warnings.push(format!("The service '{name}' uses network_mode, so its old container name '{old}' can't be kept as an alias."));
        return String::new();
    }
    let networks: Vec<String> = match service.get("networks") {
        Some(Value::Object(networks)) => networks.keys().cloned().collect(),
        Some(networks @ Value::Array(_)) => str_list(Some(networks)),
        _ => vec!["default".into()],
    };
    let all = resolved.get("networks");
    let is_own = |n: &&String| !is_external(all.and_then(|all| all.get(n.as_str())));
    let own: Vec<_> = networks.iter().filter(is_own).collect();
    if own.is_empty() {
        made.warnings.push(format!("The service '{name}' has only external networks, so its old container name '{old}' can't be kept as an alias."));
        return String::new();
    }
    let mut text = "    networks:\n".to_owned();
    for network in own {
        text += &format!("      {}:\n", quoted(network));
        text += &list("aliases", "", [old.to_owned()], "        ");
    }
    text
}

/// The name of a volume or network, if it is written in the file.
fn fixed_name<'a>(resolved: &Obj, key: &str, entry: &'a Obj) -> Option<&'a str> {
    let project = get_str(resolved, "name").unwrap_or("");
    get_str(entry, "name").filter(|name| names::is_fixed_name(key, name, project))
}

/// The entry of a volume or network with labels, and with another name than the fixed one.
fn own_entry(key: &str, fixed: Option<&str>, task: &Task) -> String {
    let mut text = format!("  {}:\n", quoted(key));
    if let Some(name) = fixed {
        let name = names::task_volume_name(task, name);
        text += &format!("    name: {}\n", quoted(&name));
    }
    text + &label_list(task, "    ")
}

fn volumes(resolved: &Obj, options: &Options, made: &mut TaskOverride) -> String {
    let mut text = String::new();
    for (key, volume) in resolved
        .get("volumes")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if is_external(Some(volume)) {
            continue;
        }
        let empty = Obj::new();
        let fixed = fixed_name(resolved, key, volume.as_object().unwrap_or(&empty));
        let is_listed = |name: &str| options.shared.iter().any(|s| s == name);
        match fixed.filter(|name| is_listed(name) || is_listed(key)) {
            Some(name) => {
                // As a whole, because external volumes must not have other settings.
                text += &format!("  {}: !override\n", quoted(key));
                text += &format!("    name: {}\n    external: true\n", quoted(name));
                made.shared_volumes.push(name.to_owned());
            }
            None => {
                if is_listed(key) {
                    made.warnings.push(format!("The volume '{key}' has no name in the Compose file, so it can't be shared between tasks. Give it a 'name:'."));
                }
                text += &own_entry(key, fixed, options.task);
            }
        }
    }
    text
}

fn networks(resolved: &Obj, options: &Options) -> String {
    let networks = resolved.get("networks").and_then(Value::as_object);
    let mut text = String::new();
    for (key, network) in networks.into_iter().flatten() {
        if !is_external(Some(network)) {
            let empty = Obj::new();
            let fixed = fixed_name(resolved, key, network.as_object().unwrap_or(&empty));
            text += &own_entry(key, fixed, options.task);
        }
    }
    text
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
pub mod tests {
    use super::*;
    use crate::yaml;
    use serde_json::json;

    pub fn task() -> Task {
        Task {
            id: "0123456789ab".into(),
            repo: "app".into(),
            worktree: "fix".into(),
            workspace: "/w/fix".into(),
            config: "/w/fix/.devcontainer/devcontainer.json".into(),
        }
    }

    /// With `tproj` as the project's name in the file.
    fn override_with(mut resolved: Value, shared: &[&str]) -> TaskOverride {
        resolved["name"] = task().compose_project().into();
        let text = resolved
            .to_string()
            .replace("tproj", &task().compose_project());
        let resolved: Value = serde_json::from_str(&text).unwrap();
        let shared: Vec<_> = shared.iter().map(|s| s.to_string()).collect();
        let options = Options {
            task: &task(),
            dev_service: "dev",
            rewrite_ports: true,
            shared: &shared,
        };
        task_override(resolved.as_object().unwrap(), "", &options)
    }

    fn override_of(resolved: Value) -> TaskOverride {
        override_with(resolved, &[])
    }

    /// The generated file, whose tags are written as `tag:<name>`.
    fn parsed(made: &TaskOverride) -> Value {
        let text = made.content.replace("!override\n", "\n");
        yaml::parse(&text.replace("!reset null", "tag:reset")).unwrap()
    }

    const LABEL: &str = "dev.dcforge.task=0123456789ab";

    fn has_label(value: &Value) -> bool {
        let labels = value["labels"].as_array();
        labels.is_some_and(|l| l.iter().any(|l| l == LABEL))
    }

    #[test]
    fn compose_ports_override() {
        let port =
            json!({"target": 5432, "published": "5432", "protocol": "tcp", "host_ip": "0.0.0.0"});
        let again = json!({"target": 5432, "published": "5433", "protocol": "tcp"});
        let resolved =
            json!({"services": {"db": {"ports": [port, again, "80:81/udp"]}, "app": {}}});
        let made = override_of(resolved);
        let expected =
            "    ports: !override\n      - '127.0.0.1::5432/tcp'\n      - '127.0.0.1::81/udp'\n";
        assert!(made.content.contains(expected), "{}", made.content);
        assert_eq!(parsed(&made)["services"]["app"]["ports"], Value::Null);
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

    #[test]
    fn resets_container_name() {
        let made = override_of(json!({
            "services": {
                "app": {"container_name": "myapp", "networks": {"n1": null, "default": null, "ext": null}},
                "db": {"network_mode": "container:myapp", "pid": "container:myapp", "ipc": "container:other",
                       "volumes_from": ["container:myapp:ro", "container:other", "x"]},
                "web": {"container_name": "w", "network_mode": "host"},
                "far": {"container_name": "f", "networks": {"ext": null}},
            },
            "networks": {"n1": {"name": "tproj_n1"}, "ext": {"name": "ext", "external": true}},
        }));
        let services = &parsed(&made)["services"];
        assert!(
            made.content.contains("    container_name: !reset null\n"),
            "{}",
            made.content
        );
        let app = &services["app"];
        assert_eq!(app["container_name"], "tag:reset");
        let aliases = json!({"aliases": ["myapp"]});
        assert_eq!(app["networks"], json!({"n1": aliases, "default": aliases}));
        let db = &services["db"];
        assert_eq!(
            (&db["network_mode"], &db["pid"]),
            (&json!("service:app"), &json!("service:app"))
        );
        assert_eq!(db["ipc"], Value::Null);
        assert_eq!(
            db["volumes_from"],
            json!(["app:ro", "container:other", "x"])
        );
        assert!(made.content.contains("volumes_from: !override\n"));
        assert_eq!(services["web"]["networks"], Value::Null);
        assert_eq!(made.warnings, [
            "The service 'web' uses network_mode, so its old container name 'w' can't be kept as an alias.",
            "The service 'far' has only external networks, so its old container name 'f' can't be kept as an alias.",
        ]);
    }

    #[test]
    fn renames_fixed_volumes_and_networks() {
        let made = override_of(json!({
            "services": {},
            "volumes": {"v1": {"name": "tproj_v1"}, "v2": {"name": "global-v2"}, "ext": {"name": "ext", "external": true}},
            "networks": {"n1": {"name": "global-n1"}, "default": {"name": "tproj_default"}, "e": {"name": "e", "external": true}},
        }));
        let made = parsed(&made);
        for (section, fixed, own, name) in [
            ("volumes", "v2", "v1", "dcforge-0123456789ab-global-v2"),
            (
                "networks",
                "n1",
                "default",
                "dcforge-0123456789ab-global-n1",
            ),
        ] {
            let section = &made[section];
            assert_eq!(section[fixed]["name"], name);
            assert_eq!(section[own]["name"], Value::Null);
            assert!(has_label(&section[fixed]) && has_label(&section[own]));
            assert_eq!(section.as_object().unwrap().len(), 2, "{section}");
        }
    }

    #[test]
    fn shares_listed_compose_volumes() {
        let volumes = json!({"services": {}, "volumes": {
            "v1": {"name": "tproj_v1"},
            "v2": {"name": "global-v2", "labels": {"x": "y"}},
            "v3": {"name": "global-v3"},
        }});
        let made = override_with(volumes, &["global-v2", "v1", "v3"]);
        for (key, name) in [("v2", "global-v2"), ("v3", "global-v3")] {
            let expected =
                format!("  '{key}': !override\n    name: '{name}'\n    external: true\n");
            assert!(made.content.contains(&expected), "{}", made.content);
        }
        assert!(has_label(&parsed(&made)["volumes"]["v1"]));
        assert_eq!(made.shared_volumes, ["global-v2", "global-v3"]);
        assert_eq!(made.warnings, ["The volume 'v1' has no name in the Compose file, so it can't be shared between tasks. Give it a 'name:'."]);
    }

    #[test]
    fn renames_built_images() {
        let build = json!({"context": "."});
        let made = override_of(json!({"services": {
            "app": {"build": build, "image": "myapp:dev"},
            "db": {"image": "postgres:16"},
            "dev": {"image": "myapp:dev"},
            "plain": {"build": build},
            "worker": {"image": "myapp:dev"},
        }}));
        let services = &parsed(&made)["services"];
        assert_eq!(services["app"]["image"], "myapp-01234567:dev");
        assert_eq!(services["worker"]["image"], "myapp-01234567:dev");
        assert!(has_label(&services["app"]["build"]) && has_label(&services["plain"]["build"]));
        for (service, key) in [
            ("db", "image"),
            ("dev", "image"),
            ("plain", "image"),
            ("db", "build"),
        ] {
            assert_eq!(services[service][key], Value::Null, "{service}");
        }
        let renamed = ["app", "worker"].map(|s| (s.to_owned(), "myapp-01234567:dev".to_owned()));
        assert_eq!(made.images, renamed);
    }

    #[test]
    fn labels_compose_resources() {
        let made = parsed(&override_of(json!({"services": {"app": {}, "db": {}}})));
        for service in ["app", "db"] {
            let service = &made["services"][service];
            assert!(has_label(service));
            let labels = service["labels"].as_array().unwrap();
            assert!(labels
                .iter()
                .any(|l| l == "dev.dcforge.task.workspace=/w/fix"));
        }
    }
}
