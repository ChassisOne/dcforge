//! The volumes of a task. They get its ID in their name, unless they are shared between tasks.

use super::TASK_LABEL;
use crate::docker::Docker;
use crate::error::Result;
use crate::js::{get_truthy, Obj};
use crate::log::{Level, Log};
use serde_json::Value;

/// The volumes that `customizations.dcforge.sharedVolumes` shares between tasks.
pub fn shared_volumes(config: &Obj, log: &Log) -> Vec<String> {
    let customizations = config.get("customizations");
    let shared = customizations.and_then(|c| c.get("dcforge")?.get("sharedVolumes"));
    let Some(shared) = shared.filter(|s| !s.is_null()) else {
        return Vec::new();
    };
    let names = shared.as_array().and_then(|names| {
        let names = names.iter().map(|n| n.as_str().map(str::to_owned));
        names.collect()
    });
    names.unwrap_or_else(|| {
        let text =
            "Ignoring customizations.dcforge.sharedVolumes, which is not an array of strings.";
        log.write(text, Level::Warning);
        Vec::new()
    })
}

/// Whether the source of a mount is the name of a volume, and not a path.
pub fn is_volume_name(source: &str) -> bool {
    let is_valid = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    source.starts_with(|c: char| c.is_ascii_alphanumeric()) && source.chars().all(is_valid)
}

/// The named volume of a mount like for `--mount`.
#[derive(Default)]
struct Named {
    /// The index of the field with the name.
    field: usize,
    name: String,
    /// Whether the volume is created with options that are only in the mount.
    has_options: bool,
}

fn named_volume(mount: &str) -> Option<Named> {
    let mut named = Named::default();
    for (i, field) in mount.split(',').enumerate() {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        match key.trim() {
            "type" if value != "volume" => return None,
            "external" if value == "true" => return None,
            "source" | "src" => (named.field, named.name) = (i, value.to_owned()),
            "volume-driver" | "volume-opt" | "volume-label" => named.has_options = true,
            _ => {}
        }
    }
    is_volume_name(&named.name).then_some(named)
}

/// Adds the prefix to the name of the volume, if it is one that is not shared.
pub fn prefix_mount_text(mount: &str, prefix: &str, shared: &[String]) -> String {
    let Some(named) = named_volume(mount).filter(|n| !shared.contains(&n.name)) else {
        return mount.to_owned();
    };
    let mut fields: Vec<_> = mount.split(',').map(str::to_owned).collect();
    let field = &mut fields[named.field];
    let key = field.split('=').next().unwrap_or("source");
    *field = format!("{key}={prefix}{}", named.name);
    if named.has_options {
        let id = prefix.trim_start_matches("dcforge-").trim_end_matches('-');
        fields.push(format!("volume-label={TASK_LABEL}={id}"));
    }
    fields.join(",")
}

/// The volume of a mount that has to be created with labels before it is used.
pub fn volume_of_mount_text(mount: &str) -> Option<String> {
    let named = named_volume(mount).filter(|n| !n.has_options);
    named.map(|n| n.name)
}

/// The name of the volume in the form of an object.
fn volume_of_object(mount: &Obj) -> Option<&str> {
    let is_volume = mount.get("type").and_then(Value::as_str) == Some("volume");
    let is_own = is_volume && get_truthy(mount, "external").is_none();
    let source = mount.get("source").and_then(Value::as_str);
    source.filter(|s| is_own && is_volume_name(s))
}

/// The mounts with the prefix before the names of volumes that are not shared.
pub fn prefix_mounts(mounts: &[Value], prefix: &str, shared: &[String]) -> Vec<Value> {
    let rewrite = |mount: &Value| match mount {
        Value::String(text) => prefix_mount_text(text, prefix, shared).into(),
        Value::Object(object) => {
            let mut object = object.clone();
            let name = volume_of_object(&object).filter(|n| !shared.iter().any(|s| s == n));
            if let Some(name) = name.map(|n| format!("{prefix}{n}")) {
                object.insert("source".into(), name.into());
            }
            object.into()
        }
        mount => mount.clone(),
    };
    mounts.iter().map(rewrite).collect()
}

/// The volumes of the mounts that have to be created before they are used.
pub fn volume_names(mounts: &[Value]) -> Vec<String> {
    let name = |mount: &Value| match mount {
        Value::String(text) => volume_of_mount_text(text),
        Value::Object(object) => volume_of_object(object).map(str::to_owned),
        _ => None,
    };
    mounts.iter().filter_map(name).collect()
}

/// Creates the missing ones with the labels. Existing volumes are left as they are.
pub fn ensure_volumes(
    docker: &Docker,
    names: &[String],
    labels: &[String],
    driver: Option<&str>,
) -> Result<()> {
    for name in names {
        if docker.capture(&["volume", "inspect", name]).is_ok() {
            continue;
        }
        let mut args = vec!["volume", "create"];
        for label in labels {
            args.extend(["--label", label]);
        }
        if let Some(driver) = driver {
            args.extend(["--driver", driver]);
        }
        args.push(name);
        docker.capture(&args)?;
    }
    Ok(())
}

/// Creates the missing shared volumes without any label, so that removing a task never finds them.
pub fn ensure_shared_volumes(docker: &Docker, names: &[String]) -> Result<()> {
    ensure_volumes(docker, names, &[], None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PREFIX: &str = "dcforge-0123456789ab-";

    #[test]
    fn prefixes_named_volumes() {
        let mounts = [
            json!("source=cache,target=/c,type=volume"),
            json!({"type": "volume", "source": "npm", "target": "/n"}),
            json!("source=/host,target=/h,type=bind"),
            json!({"type": "volume", "source": "ext", "target": "/e", "external": true}),
            json!("type=tmpfs,target=/t"),
            json!({"type": "volume", "source": "data", "target": "/d"}),
            json!("type=volume,target=/anonymous"),
        ];
        let out = prefix_mounts(&mounts, PREFIX, &["npm".into()]);
        let first = json!("source=dcforge-0123456789ab-cache,target=/c,type=volume");
        let data = json!({"type": "volume", "source": "dcforge-0123456789ab-data", "target": "/d"});
        assert_eq!(out[0], first);
        assert_eq!(out[1..5], mounts[1..5]);
        assert_eq!(out[5], data);
        assert_eq!(out[6], mounts[6]);
        let names = [
            format!("{PREFIX}cache"),
            "npm".into(),
            format!("{PREFIX}data"),
        ];
        assert_eq!(volume_names(&out), names);
    }

    #[test]
    fn labels_volumes_with_options() {
        // Creating it before would ignore the options.
        let mount = [json!("type=volume,src=nfs,dst=/n,volume-opt=type=nfs")];
        let out = prefix_mounts(&mount, PREFIX, &[]);
        let expected = "type=volume,src=dcforge-0123456789ab-nfs,dst=/n,volume-opt=type=nfs,volume-label=dev.dcforge.task=0123456789ab";
        assert_eq!(out, [json!(expected)]);
        assert!(volume_names(&out).is_empty());
        let shared = prefix_mounts(&mount, PREFIX, &["nfs".into()]);
        assert_eq!(shared, mount);
        assert!(volume_names(&shared).is_empty());
    }

    #[test]
    fn reads_shared_volumes() {
        let read = |value: Value| {
            let config = json!({"customizations": {"dcforge": {"sharedVolumes": value}}});
            shared_volumes(config.as_object().unwrap(), &Log::silent())
        };
        assert_eq!(read(json!(["a", "b"])), ["a", "b"]);
        assert!(read(json!("a")).is_empty());
        assert!(read(json!(["a", 1])).is_empty());
        assert!(shared_volumes(&Obj::new(), &Log::silent()).is_empty());
    }
}
