//! Image metadata and the merged configuration, ported from upstream's `imageMetadata.ts`.

use crate::config::Config;
use crate::error::Result;
use crate::features::FeatureSet;
use crate::js::{get_str, get_truthy, normalize_keys, stringify, to_js_string, truthy, Obj};
use crate::log::Log;
use crate::subst::env_list_to_obj;
use serde_json::Value;

pub const LABEL: &str = "devcontainer.metadata";

const CONFIG_PROPERTIES: [&str; 24] = [
    "onCreateCommand",
    "updateContentCommand",
    "postCreateCommand",
    "postStartCommand",
    "postAttachCommand",
    "waitFor",
    "customizations",
    "mounts",
    "containerEnv",
    "containerUser",
    "init",
    "privileged",
    "capAdd",
    "securityOpt",
    "remoteUser",
    "userEnvProbe",
    "remoteEnv",
    "overrideCommand",
    "portsAttributes",
    "otherPortsAttributes",
    "forwardPorts",
    "shutdownAction",
    "updateRemoteUserUID",
    "hostRequirements",
];

/// The properties of a Feature that its containers need.
const FEATURE_PROPERTIES: [&str; 12] = [
    "onCreateCommand",
    "updateContentCommand",
    "postCreateCommand",
    "postStartCommand",
    "postAttachCommand",
    "init",
    "privileged",
    "capAdd",
    "securityOpt",
    "entrypoint",
    "mounts",
    "customizations",
];

/// The properties taken from devcontainer.json for an existing container.
const UPDATEABLE_PROPERTIES: [&str; 3] = ["remoteUser", "userEnvProbe", "remoteEnv"];

/// Properties of the configuration that have another form in the merged configuration.
const REPLACED_PROPERTIES: [&str; 8] = [
    "customizations",
    "entrypoint",
    "onCreateCommand",
    "updateContentCommand",
    "postCreateCommand",
    "postStartCommand",
    "postAttachCommand",
    "shutdownAction",
];

/// Metadata entries before and after substitution.
#[derive(Clone, Debug, Default)]
pub struct Metadata {
    pub config: Vec<Obj>,
    pub raw: Vec<Obj>,
}

fn pick(o: &Obj, keys: &[&str]) -> Obj {
    keys.iter()
        .filter_map(|k| Some((k.to_string(), o.get(*k)?.clone())))
        .collect()
}

impl Metadata {
    /// Reads the label of an image or container (its `Config` from `docker inspect`).
    pub fn from_label(docker_config: &Value, config: &Config, log: &Log) -> Result<Self> {
        let raw = match label(docker_config) {
            Some(label) => match serde_json::from_str(label) {
                Ok(Value::Array(a)) => a
                    .into_iter()
                    .map(|v| v.as_object().cloned().unwrap_or_default())
                    .collect(),
                Ok(Value::Object(o)) => vec![o],
                Ok(_) => {
                    log.debug(&format!("Invalid image metadata: {label}"));
                    Vec::new()
                }
                Err(e) => {
                    log.debug(&format!("Error parsing image metadata: {e}"));
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        let raw: Vec<Obj> = raw.into_iter().map(normalize_keys).collect();
        let config = raw
            .iter()
            .map(|o| config.context.apply_obj(o))
            .collect::<Result<_>>()?;
        Ok(Metadata { config, raw })
    }

    fn with(mut self, config: &Config, properties: &[&str], omit: &[&str]) -> Self {
        let keys: Vec<_> = properties
            .iter()
            .filter(|p| !omit.contains(p))
            .copied()
            .collect();
        self.config.push(pick(&config.config, &keys));
        self.raw.push(pick(&config.raw, &keys));
        self.config.retain(|o| !o.is_empty());
        self.raw.retain(|o| !o.is_empty());
        self
    }

    /// Adds the devcontainer.json to the metadata of its base image.
    pub fn with_config(self, config: &Config, omit: &[&str]) -> Self {
        self.with(config, &CONFIG_PROPERTIES, omit)
    }

    /// Adds the Features to the metadata of their base image.
    pub fn with_features(
        mut self,
        sets: &[FeatureSet],
        config: &Config,
        omit: &[&str],
    ) -> Result<Self> {
        let properties = FEATURE_PROPERTIES.iter().filter(|p| !omit.contains(p));
        let properties: Vec<_> = properties.copied().collect();
        for set in sets {
            let mut entry = Obj::new();
            entry.insert("id".into(), set.user_id.clone().into());
            entry.extend(pick(&set.feature, &properties));
            self.config.push(config.context.apply_obj(&entry)?);
            self.raw.push(entry);
        }
        Ok(self)
    }

    /// The metadata of an existing container. The Features are used if it wasn't created for the
    /// configuration.
    pub fn from_container(
        container: &Value,
        config: &Config,
        features: &[FeatureSet],
        id_labels: Option<&[String]>,
        log: &Log,
    ) -> Result<Self> {
        let docker_config = &container["Config"];
        if label(docker_config).is_none() {
            let metadata = Metadata::default().with_features(features, config, &[])?;
            return Ok(metadata.with_config(config, &[]));
        }
        let metadata = Self::from_label(docker_config, config, log)?;
        let labels = &docker_config["Labels"];
        let has_labels = |id_labels: &[String]| {
            let id_labels = env_list_to_obj(id_labels);
            let mut names = id_labels.keys();
            names.all(|k| labels.get(k).is_some_and(truthy))
        };
        let created_for_config = id_labels.is_some_and(has_labels);
        Ok(if created_for_config {
            // The label already includes the devcontainer.json.
            metadata.with(config, &UPDATEABLE_PROPERTIES, &[])
        } else {
            metadata
                .with_features(features, config, &[])?
                .with_config(config, &[])
        })
    }

    /// The value for the label of a container.
    pub fn label_value(&self) -> String {
        stringify(&Value::Array(
            self.raw.iter().cloned().map(Value::Object).collect(),
        ))
    }

    /// The `LABEL` instruction for a Dockerfile.
    pub fn dockerfile_label(&self) -> String {
        if self.raw.is_empty() {
            return String::new();
        }
        let entries: Vec<_> = self
            .raw
            .iter()
            .map(|o| {
                let mut escaped = String::new();
                for c in stringify(&Value::Object(o.clone())).chars() {
                    if matches!(c, '"' | '\\' | '$') {
                        escaped.push('\\');
                    }
                    escaped.push(c);
                }
                format!(" \\\n{escaped}")
            })
            .collect();
        format!("LABEL {LABEL}=\"[{} \\\n]\"", entries.join(","))
    }

    /// The commands for a lifecycle hook with the names of their origins.
    pub fn commands(&self, hook: &str) -> Vec<(String, Value)> {
        self.config
            .iter()
            .filter_map(|entry| {
                let command = get_truthy(entry, hook)?.clone();
                let origin = match entry.get("id").filter(|id| !id.is_null()) {
                    Some(id) => format!("Feature '{}'", to_js_string(id)),
                    None => "devcontainer.json".into(),
                };
                Some((origin, command))
            })
            .collect()
    }
}

fn label(docker_config: &Value) -> Option<&str> {
    docker_config["Labels"][LABEL]
        .as_str()
        .filter(|s| !s.is_empty())
}

/// Merges the metadata into the configuration.
pub fn merge(config: &Obj, metadata: &[Obj]) -> Obj {
    let mut merged = config.clone();
    for key in REPLACED_PROPERTIES {
        merged.shift_remove(key);
    }
    let mut set = |key: &str, value: Option<Value>| match value {
        Some(value) => {
            merged.insert(key.into(), value);
        }
        None => {
            merged.shift_remove(key);
        }
    };
    let any = |key: &str| metadata.iter().any(|e| get_truthy(e, key).is_some());
    let last = |key: &str| {
        metadata
            .iter()
            .rev()
            .find_map(|e| get_truthy(e, key))
            .cloned()
    };
    let last_bool = |key: &str| {
        metadata
            .iter()
            .rev()
            .find_map(|e| e.get(key).filter(|v| v.is_boolean()))
            .cloned()
    };
    let assign = |key: &str| {
        let mut all = Obj::new();
        for entry in metadata {
            if let Some(Value::Object(o)) = entry.get(key) {
                all.extend(o.clone());
            }
        }
        Some(Value::Object(normalize_keys(all)))
    };
    let commands = |key: &str| {
        Some(Value::Array(
            metadata
                .iter()
                .filter_map(|e| get_truthy(e, key))
                .cloned()
                .collect(),
        ))
    };

    set("init", Some(any("init").into()));
    set("privileged", Some(any("privileged").into()));
    set("capAdd", union(metadata, "capAdd"));
    set("securityOpt", union(metadata, "securityOpt"));
    let entrypoints: Vec<_> = metadata
        .iter()
        .filter_map(|e| get_truthy(e, "entrypoint"))
        .cloned()
        .collect();
    set("entrypoints", non_empty(entrypoints));
    set("mounts", merge_mounts(metadata));
    set("customizations", merge_customizations(metadata));
    set("onCreateCommands", commands("onCreateCommand"));
    set("updateContentCommands", commands("updateContentCommand"));
    set("postCreateCommands", commands("postCreateCommand"));
    set("postStartCommands", commands("postStartCommand"));
    set("postAttachCommands", commands("postAttachCommand"));
    set("waitFor", last("waitFor"));
    set("remoteUser", last("remoteUser"));
    set("containerUser", last("containerUser"));
    set("userEnvProbe", last("userEnvProbe"));
    set("remoteEnv", assign("remoteEnv"));
    set("containerEnv", assign("containerEnv"));
    set("overrideCommand", last_bool("overrideCommand"));
    set("portsAttributes", assign("portsAttributes"));
    set("otherPortsAttributes", last("otherPortsAttributes"));
    set("forwardPorts", merge_forward_ports(metadata));
    set("shutdownAction", last("shutdownAction"));
    set("updateRemoteUserUID", last_bool("updateRemoteUserUID"));
    set("hostRequirements", merge_host_requirements(metadata));
    merged
}

fn non_empty(values: Vec<Value>) -> Option<Value> {
    (!values.is_empty()).then_some(Value::Array(values))
}

/// All elements of a property, which is usually an array.
fn elements<'a>(metadata: &'a [Obj], key: &'a str) -> impl Iterator<Item = &'a Value> {
    metadata
        .iter()
        .filter_map(move |e| get_truthy(e, key))
        .flat_map(|v| match v {
            Value::Array(a) => a.iter().collect::<Vec<_>>(),
            other => vec![other],
        })
}

fn dedupe(values: impl Iterator<Item = Value>) -> Vec<Value> {
    let mut seen = Vec::new();
    for value in values {
        if !seen.contains(&value) {
            seen.push(value);
        }
    }
    seen
}

fn union(metadata: &[Obj], key: &str) -> Option<Value> {
    non_empty(dedupe(elements(metadata, key).cloned()))
}

/// The last mount for each target.
fn merge_mounts(metadata: &[Obj]) -> Option<Value> {
    let mut seen = Vec::new();
    let mut mounts = Vec::new();
    for mount in elements(metadata, "mounts")
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let target = match mount {
            Value::String(s) => mount_target(s).map(str::to_owned),
            other => other.get("target").map(to_js_string),
        };
        if !seen.contains(&target) {
            seen.push(target);
            mounts.push(mount.clone());
        }
    }
    mounts.reverse();
    non_empty(mounts)
}

fn mount_target(mount: &str) -> Option<&str> {
    mount
        .split(',')
        .filter_map(|field| {
            let mut parts = field.split('=');
            let key = parts.next()?;
            matches!(key, "target" | "dst" | "destination").then(|| parts.next().unwrap_or(""))
        })
        .next_back()
}

fn merge_customizations(metadata: &[Obj]) -> Option<Value> {
    let mut all = Obj::new();
    for entry in metadata {
        if let Some(Value::Object(customizations)) = entry.get("customizations") {
            for (key, value) in customizations {
                let list = all
                    .entry(key.clone())
                    .or_insert_with(|| Value::Array(Vec::new()));
                list.as_array_mut().unwrap().push(value.clone());
            }
        }
    }
    (!all.is_empty()).then(|| Value::Object(normalize_keys(all)))
}

/// A number and `localhost:<number>` are the same port.
fn merge_forward_ports(metadata: &[Obj]) -> Option<Value> {
    non_empty(dedupe(elements(metadata, "forwardPorts").map(|port| {
        let number = port
            .as_str()
            .and_then(|s| s.strip_prefix("localhost:"))
            .and_then(|s| s.parse::<u32>().ok());
        number.map_or_else(|| port.clone(), Value::from)
    })))
}

fn merge_host_requirements(metadata: &[Obj]) -> Option<Value> {
    let all: Vec<_> = metadata
        .iter()
        .filter_map(|e| e.get("hostRequirements").and_then(Value::as_object))
        .collect();
    let cpus = all
        .iter()
        .filter_map(|r| r.get("cpus")?.as_f64())
        .fold(0.0, f64::max);
    let bytes = |key| {
        all.iter()
            .map(|r| parse_bytes(get_str(r, key)))
            .fold(0, u64::max)
    };
    let (memory, storage) = (bytes("memory"), bytes("storage"));
    let gpu = all
        .iter()
        .map(|r| r.get("gpu").cloned())
        .fold(None, merge_gpu);
    if cpus == 0.0 && memory == 0 && storage == 0 && !gpu.as_ref().is_some_and(truthy) {
        return None;
    }
    let mut merged = Obj::new();
    merged.insert("cpus".into(), cpus.into());
    if memory > 0 {
        merged.insert("memory".into(), memory.to_string().into());
    }
    if storage > 0 {
        merged.insert("storage".into(), storage.to_string().into());
    }
    if let Some(gpu) = gpu {
        merged.insert("gpu".into(), gpu);
    }
    Some(merged.into())
}

fn merge_gpu(a: Option<Value>, b: Option<Value>) -> Option<Value> {
    let unset = |v: &Option<Value>| matches!(v, None | Some(Value::Bool(false)));
    if unset(&a) {
        return b;
    }
    if unset(&b) || (a == b && a == Some("optional".into())) {
        return a;
    }
    let field = |v: &Option<Value>, key: &str| v.as_ref().and_then(|v| v.get(key)).cloned();
    let cores = [&a, &b]
        .iter()
        .filter_map(|v| field(v, "cores")?.as_f64())
        .fold(0.0, f64::max);
    let memory = [&a, &b]
        .iter()
        .map(|v| parse_bytes(field(v, "memory").as_ref().and_then(Value::as_str)))
        .fold(0, u64::max);
    let mut merged = Obj::new();
    if cores > 0.0 {
        merged.insert("cores".into(), cores.into());
    }
    if memory > 0 {
        merged.insert("memory".into(), memory.to_string().into());
    }
    Some(merged.into())
}

fn parse_bytes(size: Option<&str>) -> u64 {
    let size = size.unwrap_or("0");
    let digits = size.trim_end_matches(|c: char| !c.is_ascii_digit());
    let factor = match &size[digits.len()..] {
        "" => 1,
        "kb" => 1 << 10,
        "mb" => 1 << 20,
        "gb" => 1 << 30,
        "tb" => 1 << 40,
        _ => return 0,
    };
    digits.parse::<u64>().unwrap_or(0).saturating_mul(factor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn objs(v: Value) -> Vec<Obj> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_object().unwrap().clone())
            .collect()
    }

    fn merged(config: Value, metadata: Value) -> Value {
        Value::Object(merge(config.as_object().unwrap(), &objs(metadata)))
    }

    #[test]
    fn merges_entries() {
        let m = merged(
            json!({"image": "x", "init": false, "onCreateCommand": "b"}),
            json!([
                {"id": "f", "init": true, "capAdd": ["A"], "entrypoint": "/e", "onCreateCommand": "a",
                 "mounts": ["source=a,target=/t", {"type": "volume", "target": "/u"}],
                 "remoteEnv": {"A": "1", "B": "1"}, "forwardPorts": [80, "localhost:81"],
                 "customizations": {"vscode": 1}, "hostRequirements": {"memory": "1gb", "gpu": "optional"}},
                {"onCreateCommand": "b", "capAdd": ["A", "B"], "mounts": ["src=b,dst=/t"],
                 "remoteEnv": {"B": "2"}, "forwardPorts": [81, "db:1"], "remoteUser": "u",
                 "customizations": {"vscode": 2}, "hostRequirements": {"cpus": 2, "gpu": true},
                 "overrideCommand": false}
            ]),
        );
        assert_eq!(
            m,
            json!({
                "image": "x", "init": true, "privileged": false, "capAdd": ["A", "B"],
                "entrypoints": ["/e"], "mounts": [{"type": "volume", "target": "/u"}, "src=b,dst=/t"],
                "customizations": {"vscode": [1, 2]}, "onCreateCommands": ["a", "b"],
                "updateContentCommands": [], "postCreateCommands": [], "postStartCommands": [],
                "postAttachCommands": [], "remoteUser": "u", "remoteEnv": {"A": "1", "B": "2"},
                "containerEnv": {}, "overrideCommand": false, "portsAttributes": {},
                "forwardPorts": [80, 81, "db:1"],
                "hostRequirements": {"cpus": 2.0, "memory": "1073741824", "gpu": {}}
            })
        );
        assert!(
            stringify(&m).starts_with(r#"{"image":"x","init":true,"privileged":false,"capAdd""#)
        );
    }

    #[test]
    fn parses_bytes() {
        assert_eq!(parse_bytes(Some("4gb")), 4 << 30);
        assert_eq!(parse_bytes(Some("12")), 12);
        assert_eq!(parse_bytes(Some("4 gb")), 0);
        assert_eq!(parse_bytes(None), 0);
    }

    #[test]
    fn escapes_dockerfile_label() {
        let raw = objs(json!([{"id": "a$b"}, {"x": "q\"\\"}]));
        let m = Metadata {
            config: raw.clone(),
            raw,
        };
        assert_eq!(
            m.dockerfile_label(),
            "LABEL devcontainer.metadata=\"[ \\\n{\\\"id\\\":\\\"a\\$b\\\"}, \\\n{\\\"x\\\":\\\"q\\\\\\\"\\\\\\\\\\\"} \\\n]\""
        );
    }
}
