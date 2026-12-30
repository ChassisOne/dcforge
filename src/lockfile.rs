//! The lockfile with the resolved versions of Features, ported from upstream's `lockfile.ts`.

use crate::error::{Error, Result};
use crate::features::{FeatureSet, Source};
use crate::js::{locale_compare, stringify_pretty, Obj};
use crate::paths;
use serde_json::{json, Value};
use std::io::ErrorKind;

/// What to do with the lockfile when installing Features.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Mode {
    /// Use it and update it.
    #[default]
    Update,
    /// Fail if it isn't up to date.
    Frozen,
    Ignore,
    /// Use it, but leave it as it is.
    ReadOnly,
}

/// Its path for the configuration file.
pub fn path(config_path: &str) -> String {
    let hidden = paths::basename(config_path).starts_with('.');
    let name = if hidden {
        ".devcontainer-lock.json"
    } else {
        "devcontainer-lock.json"
    };
    paths::resolve(paths::dirname(config_path), name)
}

fn read_if_exists(path: &str) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::open(&e, path)),
    }
}

#[derive(Debug)]
pub struct Lockfile(Value);

impl Lockfile {
    pub fn read(config_path: &str) -> Result<Option<Self>> {
        let content = read_if_exists(&path(config_path))?.unwrap_or_default();
        let text = String::from_utf8_lossy(&content);
        // Without content it only marks that there should be a lockfile.
        if text.trim().is_empty() {
            return Ok(None);
        }
        let json = serde_json::from_str(&text);
        json.map(|j| Some(Lockfile(j))).map_err(|e| {
            let path = path(config_path);
            Error::new(format!("Failed to parse {path}: {e}"))
        })
    }

    fn get(&self, id: &str, field: &str) -> Result<Option<&str>> {
        let Some(features) = self.0.get("features").filter(|f| !f.is_null()) else {
            return Err(Error::new(format!(
                "Cannot read properties of undefined (reading '{id}')"
            )));
        };
        let value = features.get(id).and_then(|f| f.get(field)?.as_str());
        Ok(value.filter(|v| !v.is_empty()))
    }

    pub fn integrity(&self, id: &str) -> Result<Option<&str>> {
        self.get(id, "integrity")
    }

    pub fn version(&self, id: &str) -> Result<Option<&str>> {
        self.get(id, "version")
    }
}

/// The content for these Features, except for those that aren't in the configuration.
pub fn generate(sets: &[FeatureSet], excluded: impl Fn(&str) -> bool) -> Value {
    let mut entries: Vec<_> = sets
        .iter()
        .filter(|set| !excluded(&set.user_id))
        .filter_map(|set| {
            let digest = set.computed_digest.as_deref().unwrap_or("undefined");
            let resolved = match &set.source {
                Source::Oci { reference, .. } => {
                    format!("{}/{}@{digest}", reference.registry, reference.path)
                }
                Source::Tarball { uri } => uri.clone(),
                _ => return None,
            };
            let mut entry = Obj::new();
            if let Some(version) = set.feature.get("version") {
                entry.insert("version".into(), version.clone());
            }
            entry.insert("resolved".into(), resolved.into());
            if let Some(digest) = &set.computed_digest {
                entry.insert("integrity".into(), digest.clone().into());
            }
            let depends_on = set.feature.get("dependsOn").and_then(Value::as_object);
            if let Some(depends_on) = depends_on.filter(|d| !d.is_empty()) {
                let ids: Vec<_> = depends_on.keys().cloned().collect();
                entry.insert("dependsOn".into(), ids.into());
            }
            Some((set.user_id.clone(), entry))
        })
        .collect();
    entries.sort_by(|a, b| locale_compare(&a.0, &b.0));
    let mut features = Obj::new();
    for (id, entry) in entries {
        features.insert(id, entry.into());
    }
    json!({ "features": features })
}

pub fn to_text(lockfile: &Value) -> String {
    stringify_pretty(lockfile, 2) + "\n"
}

/// Writes the lockfile if something else than its formatting changed, and if the mode allows that.
pub fn write(config_path: &str, lockfile: &Value, mode: Mode) -> Result<()> {
    if matches!(mode, Mode::Ignore | Mode::ReadOnly) {
        return Ok(());
    }
    let frozen = mode == Mode::Frozen;
    let path = path(config_path);
    let old = read_if_exists(&path)?;
    if frozen && old.is_none() {
        return Err(Error::new("Lockfile does not exist."));
    }
    let old: Option<Value> = old.and_then(|o| serde_json::from_slice(&o).ok());
    let new = to_text(lockfile);
    if old.is_some_and(|o| to_text(&o) == new) {
        return Ok(());
    }
    if frozen {
        return Err(Error::new("Lockfile does not match."));
    }
    std::fs::write(&path, new).map_err(|e| Error::open(&e, &path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn names() {
        assert_eq!(path("/a/devcontainer.json"), "/a/devcontainer-lock.json");
        assert_eq!(path("/a/.devcontainer.json"), "/a/.devcontainer-lock.json");
    }

    #[test]
    fn writes_only_changes() {
        let folder = std::env::temp_dir().join(format!("dcforge-lock-{}", paths::unique_name()));
        std::fs::create_dir(&folder).unwrap();
        let config = folder.join("devcontainer.json");
        let config = config.to_str().unwrap();
        let file = path(config);
        let lockfile = json!({"features": {"a": {"version": "1.0.0", "integrity": "sha256:1"}}});
        let message = |r: Result<()>| r.unwrap_err().message;

        assert!(Lockfile::read(config).unwrap().is_none());
        assert_eq!(
            message(write(config, &lockfile, Mode::Frozen)),
            "Lockfile does not exist."
        );
        write(config, &lockfile, Mode::ReadOnly).unwrap();
        assert!(Lockfile::read(config).unwrap().is_none() && !Path::new(&file).exists());
        write(config, &lockfile, Mode::Update).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), to_text(&lockfile));
        let read = Lockfile::read(config).unwrap().unwrap();
        assert_eq!(read.integrity("a").unwrap(), Some("sha256:1"));
        assert_eq!(read.version("b").unwrap(), None);

        // Other formatting is kept.
        std::fs::write(&file, lockfile.to_string()).unwrap();
        write(config, &lockfile, Mode::Frozen).unwrap();
        write(config, &lockfile, Mode::Update).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            lockfile.to_string()
        );

        let other = json!({"features": {}});
        write(config, &other, Mode::ReadOnly).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            lockfile.to_string()
        );
        assert_eq!(
            message(write(config, &other, Mode::Frozen)),
            "Lockfile does not match."
        );
        std::fs::write(&file, "").unwrap();
        assert!(Lockfile::read(config).unwrap().is_none());
        std::fs::write(&file, "{}").unwrap();
        assert!(Lockfile::read(config)
            .unwrap()
            .unwrap()
            .integrity("a")
            .is_err());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
