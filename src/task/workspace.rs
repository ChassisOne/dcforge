//! The workspace has the same path in the container of a task as on the host, so that agents on the
//! host can use the same paths for files and commands.

use super::{SCHEMA, SCHEMA_LABEL};
use crate::error::{Error, Result};
use crate::js::{get_str, get_truthy, Obj};
use crate::worktree::{self, strip_folder, Mount};
use serde_json::{json, Value};

/// The mounts to add so that the container has the workspace at the path of the host. `root` is the
/// folder to mount, and the workspace is in it.
///
/// `mounts` are those of the container. What they have in the workspace where the configuration
/// puts that is also mounted at the path of the host, and the other way around.
pub fn same_path_mounts(root: &str, workspace: &str, mounts: &[Value]) -> Vec<Value> {
    let parsed: Vec<_> = mounts.iter().filter_map(Mount::parse).collect();
    let mut added = Vec::new();
    if !parsed.iter().any(|m| m.map(root).as_deref() == Some(root)) {
        let quote = if root.contains(',') { "\"" } else { "" };
        let field = |name: &str| format!("{quote}{name}={root}{quote}");
        added.push(format!("type=bind,{},{}", field("source"), field("target")).into());
    }
    let pairs = folder_pairs(root, workspace, &parsed);
    let mut targets: Vec<_> = parsed.iter().map(|m| m.target.clone()).collect();
    for mount in mounts {
        let Some(target) = Mount::parse(mount).map(|m| m.target) else {
            continue;
        };
        for (configured, host) in &pairs {
            for (from, to) in [(configured, host), (host, configured)] {
                let inside = strip_folder(&target, from).filter(|path| !path.is_empty());
                let Some(new) = inside.map(|path| format!("{to}/{path}")) else {
                    continue;
                };
                if !targets.contains(&new) {
                    added.push(with_target(mount, &new));
                    targets.push(new);
                }
            }
        }
    }
    added
}

/// Where the configuration mounts the root or the workspace, and the path of the host.
fn folder_pairs(root: &str, workspace: &str, mounts: &[Mount]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for folder in [root, workspace] {
        for target in mounts.iter().filter_map(|m| m.map(folder)) {
            let pair = (target, folder.to_owned());
            if pair.0 != pair.1 && pair.0 != "/" && !pairs.contains(&pair) {
                pairs.push(pair);
            }
        }
    }
    pairs
}

/// The same mount at another place.
fn with_target(mount: &Value, target: &str) -> Value {
    let is_target = |key: &str| matches!(key, "target" | "dst" | "destination");
    match mount {
        Value::Object(fields) => {
            let other = |(key, _): &(&String, &Value)| !is_target(key);
            let other = fields.iter().filter(other);
            let mut fields: Obj = other.map(|(k, v)| (k.clone(), v.clone())).collect();
            fields.insert("target".into(), target.into());
            fields.into()
        }
        mount => {
            let text = mount.as_str().unwrap_or("");
            let fields = worktree::split_fields(text).map(|field| {
                let key = field.trim_matches('"').split('=').next().unwrap_or("");
                if !is_target(key) {
                    return field.to_owned();
                }
                let quote = if target.contains(',') { "\"" } else { "" };
                format!("{quote}target={target}{quote}")
            });
            fields.collect::<Vec<_>>().join(",").into()
        }
    }
}

/// Names for the volumes in the workspace that have none, so that two paths can have the same one.
/// They replace those of the service.
pub fn name_anonymous_volumes(root: &str, workspace: &str, volumes: &[Value]) -> Vec<Value> {
    let parsed: Vec<_> = volumes.iter().filter_map(Mount::parse).collect();
    let pairs = folder_pairs(root, workspace, &parsed);
    let named = volumes.iter().filter_map(|volume| {
        let fields = volume.as_object()?;
        if get_str(fields, "type") != Some("volume") || get_truthy(fields, "source").is_some() {
            return None;
        }
        let target = get_str(fields, "target")?;
        let folders = pairs.iter().flat_map(|(a, b)| [a, b]);
        let path = folders
            .filter_map(|f| strip_folder(target, f))
            .find(|p| !p.is_empty())?;
        let valid = |c: char| match c {
            '/' => '.',
            c if c.is_ascii_alphanumeric() || "_.-".contains(c) => c,
            _ => '_',
        };
        let path: String = path.chars().map(valid).collect();
        let mut fields = fields.clone();
        fields.insert("source".into(), format!("workspace-{path}").into());
        Some(fields.into())
    });
    named.collect()
}

/// The volumes of a service as objects, which is how Docker Compose shows them. podman-compose can
/// leave them as text.
pub fn service_volumes(service: &Obj) -> Vec<Value> {
    let volumes = service.get("volumes").and_then(Value::as_array);
    let to_object = |volume: &Value| {
        let Some(text) = volume.as_str() else {
            return Some(volume.clone());
        };
        let mut parts = text.split(':');
        let (source, target) = (parts.next()?, parts.next()?);
        let is_path = source.starts_with(['/', '.', '~']);
        let kind = if is_path { "bind" } else { "volume" };
        let read_only = parts
            .next()
            .is_some_and(|o| o.split(',').any(|o| o == "ro"));
        let mut mount = json!({"type": kind, "source": source, "target": target});
        if read_only {
            mount["read_only"] = true.into();
        }
        Some(mount)
    };
    volumes
        .into_iter()
        .flatten()
        .filter_map(to_object)
        .collect()
}

/// An error if the container would not work with a mount there.
pub fn check_path(path: &str) -> Result<()> {
    const SYSTEM: [&str; 12] = [
        "/", "/usr", "/etc", "/bin", "/sbin", "/lib", "/var", "/dev", "/proc", "/sys", "/home",
        "/root",
    ];
    if SYSTEM.contains(&path) {
        return Err(Error::described(format!("The environment of a task has the workspace at the same path as this computer, which is not possible for {path}. Move the project to another folder.")));
    }
    Ok(())
}

/// Whether we can use the container. Those of other versions are not replaced on their own, because
/// that would also remove the volumes.
pub fn check_schema(container: &Value) -> Result<()> {
    if container["Config"]["Labels"][SCHEMA_LABEL] == SCHEMA {
        return Ok(());
    }
    Err(Error::described("This environment was created by another version of dcforge. Run 'dcforge task rm' and then 'dcforge task up'."))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIND: &str = "type=bind,source=/src/app,target=/src/app";

    #[test]
    fn repeats_inner_mounts() {
        let mounts = [
            json!("type=bind,source=/src/app,target=/w"),
            json!("source=nm,target=/w/node_modules,type=volume,readonly"),
            json!({"type": "volume", "source": "c", "target": "/cache"}),
            json!({"type": "volume", "source": "d", "target": "/w/d", "read_only": true}),
            json!({"type": "tmpfs", "target": "/w/tmp"}),
            json!("source=e,target=/src/app/e,type=volume"),
        ];
        let expected = [
            json!(BIND),
            json!("source=nm,target=/src/app/node_modules,type=volume,readonly"),
            json!({"type": "volume", "source": "d", "target": "/src/app/d", "read_only": true}),
            json!("source=e,target=/w/e,type=volume"),
        ];
        assert_eq!(same_path_mounts("/src/app", "/src/app", &mounts), expected);
        // With quotes.
        let mounts = [
            json!("type=bind,source=/src/app,target=/w"),
            json!("type=bind,\"src=/a,b\",\"dst=/w/a,b\""),
        ];
        let made = same_path_mounts("/src/app", "/src/app", &mounts);
        assert_eq!(
            made[1..],
            [json!("type=bind,\"src=/a,b\",\"target=/src/app/a,b\"")]
        );
    }

    #[test]
    fn repeats_only_in_the_workspace() {
        // The configured folder is not the workspace.
        let mounts = [json!("source=c,target=/cache,type=volume")];
        let made = same_path_mounts("/src/app", "/src/app", &mounts);
        assert_eq!(made, [json!(BIND)]);
        // Only a folder of the repository is mounted.
        let mounts = [
            json!({"type": "bind", "source": "/src/app/sub", "target": "/w"}),
            json!({"type": "volume", "source": "nm", "target": "/w/nm"}),
        ];
        let made = same_path_mounts("/src/app", "/src/app/sub", &mounts);
        let volume = json!({"type": "volume", "source": "nm", "target": "/src/app/sub/nm"});
        assert_eq!(made, [json!(BIND), volume]);
    }

    #[test]
    fn nothing_if_already_there() {
        for mounts in [
            vec![json!(BIND)],
            vec![json!({"type": "bind", "source": "/src", "target": "/src"})],
            vec![
                json!(BIND),
                json!("source=/src/app,target=/w,type=bind"),
                json!("source=a,target=/w/a,type=volume"),
                json!("source=b,target=/src/app/a,type=volume"),
            ],
        ] {
            assert!(same_path_mounts("/src/app", "/src/app", &mounts).is_empty());
        }
    }

    #[test]
    fn names_anonymous_volumes() {
        let volumes = [
            json!({"type": "bind", "source": "/src/app", "target": "/w"}),
            json!({"type": "volume", "target": "/w/a/node_modules", "volume": {}}),
            json!({"type": "volume", "target": "/other"}),
        ];
        let named = name_anonymous_volumes("/src/app", "/src/app", &volumes);
        let expected = json!({"type": "volume", "source": "workspace-a.node_modules", "target": "/w/a/node_modules", "volume": {}});
        assert_eq!(named, [expected]);
    }

    #[test]
    fn refuses_system_folders() {
        for path in ["/", "/usr", "/home", "/proc"] {
            let error = check_path(path).unwrap_err();
            assert!(error.message.contains(path), "{error}");
        }
        for path in ["/usr/src/app", "/home/me", "/srv"] {
            check_path(path).unwrap();
        }
    }

    #[test]
    fn schema() {
        let container = |schema: Value| json!({"Config": {"Labels": {SCHEMA_LABEL: schema}}});
        check_schema(&container("2".into())).unwrap();
        for schema in [json!("1"), Value::Null] {
            let error = check_schema(&container(schema)).unwrap_err();
            assert_eq!(error.message, "This environment was created by another version of dcforge. Run 'dcforge task rm' and then 'dcforge task up'.");
        }
    }
}
