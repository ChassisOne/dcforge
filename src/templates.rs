//! `templates apply` and `templates metadata`.

use crate::archive;
use crate::error::{Error, Result};
use crate::js::{get_truthy, to_js_string, truthy, Obj};
use crate::jsonc;
use crate::log::{Level, Log};
use crate::oci::{Client, Reference};
use regex::{Captures, Regex};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const METADATA_FILE: &str = "devcontainer-template.json";

/// The arguments of `templates apply`.
pub struct Apply {
    pub id: String,
    /// JSON.
    pub options: String,
    /// JSON.
    pub features: String,
    /// JSON.
    pub omitted: String,
    pub folder: String,
}

struct Arguments {
    options: Obj,
    /// The Features with their options.
    features: Vec<(String, Value)>,
    /// The paths that are left out.
    omitted: Vec<String>,
}

fn parse(apply: &Apply, log: &Log) -> Option<Arguments> {
    let invalid = |text: &str| {
        log.error(text);
        log.error("Invalid template arguments provided.");
        None
    };
    let options = match jsonc::parse_with_errors(&apply.options) {
        (Some(Value::Object(options)), 0) => options,
        (_, 0) => return invalid("Invalid template options provided. Expected an object."),
        _ => return invalid("The template options are not valid JSON."),
    };
    if options.values().any(|v| !v.is_string()) {
        return invalid("Invalid template options provided. Expected string values.");
    }
    let Some(Value::Array(list)) = jsonc::parse(&apply.features) else {
        return invalid("Invalid template options provided. Expected an array.");
    };
    let mut features = Vec::new();
    for feature in &list {
        let Some(id) = feature.get("id").filter(|id| truthy(id)) else {
            return invalid("Feature entry requires an Id.");
        };
        let options = feature.get("options").filter(|o| !o.is_null()).cloned();
        features.push((to_js_string(id), options.unwrap_or_else(|| json!({}))));
    }
    let omitted = match jsonc::parse(&apply.omitted) {
        Some(Value::Array(paths)) => paths.iter().map(to_js_string).collect(),
        _ => {
            log.error("Invalid '--omitPaths' argument provided. Provide as a JSON array, eg: '[\".github/*\", \"dir/a/*\", \"file.ts\"]'");
            return None;
        }
    };
    Some(Arguments {
        options,
        features,
        omitted,
    })
}

/// `templates apply`. Returns the files, or `None` after logging what is wrong.
pub fn apply(apply: &Apply, oci: &Client) -> Result<Option<Vec<String>>> {
    let log = &oci.session.log;
    let Some(arguments) = parse(apply, log) else {
        return Ok(None);
    };
    let Arguments {
        mut options,
        features,
        omitted,
    } = arguments;
    let id = &apply.id;
    let failed = |text: String| {
        log.error(&text);
        log.error(&format!("Failed to fetch template '{id}'."));
        Ok(None)
    };
    let Some(reference) = Reference::parse(id, Some(log))? else {
        return failed(format!("Failed to parse template ref for {id}"));
    };
    let Some(manifest) = oci.manifest(&reference, None)? else {
        return failed(format!("Failed to fetch template manifest for {id}"));
    };
    let layer = match oci.layer(&reference, &manifest) {
        Ok(layer) => layer,
        Err(e) => return failed(e.message),
    };
    let folder = Path::new(&apply.folder);
    let files = archive::extract(&layer, folder, |path| {
        if is_in_git_folder(path) {
            let text = format!("Skipping '{path}' of the template: hooks and other files in .git could run commands on this computer.");
            log.write(&text, Level::Warning);
            return false;
        }
        !is_omitted(path, &omitted)
    })?;
    log.write(
        &format!("Files extracted: {}", files.join(", ")),
        Level::Trace,
    );

    let metadata = archive::read(&layer, METADATA_FILE)?;
    let metadata = metadata.and_then(|m| jsonc::parse(&String::from_utf8_lossy(&m)));
    add_defaults(&mut options, metadata.as_ref());
    // Those that are links now could change files elsewhere.
    let own: Vec<_> = files
        .iter()
        .filter(|f| archive::is_inside(folder, f))
        .collect();
    for file in &own {
        replace_options(&folder.join(file), &options, log)?;
    }
    if !features.is_empty() {
        match own.iter().find(|f| f.ends_with("devcontainer.json")) {
            Some(file) => add_features(&folder.join(file), &features)?,
            None => {
                log.error("Could not find a devcontainer.json to apply selected Features onto.")
            }
        }
    }
    Ok(Some(files))
}

/// Whether Git could use the file, also where the case or some characters do not matter.
fn is_in_git_folder(path: &str) -> bool {
    path.split('/').any(|name| {
        let name = name.trim_end_matches(['.', ' ']);
        let ascii = name.chars().filter(char::is_ascii);
        ascii.collect::<String>().eq_ignore_ascii_case(".git")
    })
}

/// The paths can end with `/*` for everything in a folder.
fn is_omitted(path: &str, omitted: &[String]) -> bool {
    let path = path.strip_prefix("./").unwrap_or(path);
    let is_metadata = [METADATA_FILE, "README.md", "NOTES.md"].contains(&path);
    is_metadata
        || omitted.iter().any(|o| match o.strip_suffix('*') {
            Some(folder) if folder.ends_with('/') => path.starts_with(folder),
            _ => path == o,
        })
}

fn add_defaults(options: &mut Obj, metadata: Option<&Value>) {
    let known = metadata.and_then(|m| m.get("options"));
    for (name, option) in known.and_then(Value::as_object).into_iter().flatten() {
        let is_supported = matches!(option["type"].as_str(), Some("string" | "boolean"));
        let default = option.get("default").filter(|d| is_supported && truthy(d));
        if let (Some(default), false) = (default, options.contains_key(name)) {
            options.insert(name.clone(), to_js_string(default).into());
        }
    }
}

/// Replaces `${templateOption:name}` in a text file.
fn replace_options(file: &PathBuf, options: &Obj, log: &Log) -> Result<()> {
    let content = std::fs::read(file)?;
    // Upstream breaks binary files here.
    let Ok(text) = std::str::from_utf8(&content) else {
        return Ok(());
    };
    let pattern =
        Regex::new(r"\$\{templateOption:\s*([A-Za-z0-9_]+?)\s*\}").expect("valid pattern");
    let replaced = pattern.replace_all(text, |captures: &Captures| {
        let name = &captures[1];
        let value = get_truthy(options, name).map(to_js_string);
        let value = value.unwrap_or_default();
        log.write(&format!("Replacing {name} with {value}"), Level::Info);
        value
    });
    if replaced != text {
        std::fs::write(file, replaced.as_bytes())?;
    }
    Ok(())
}

fn add_features(file: &Path, features: &[(String, Value)]) -> Result<()> {
    let text = std::fs::read(file)?;
    let mut text = String::from_utf8_lossy(&text).into_owned();
    let invalid = || Error::new(format!("Could not add Features to '{}'.", file.display()));
    let config = jsonc::parse(&text).ok_or_else(invalid)?;
    let has_features = config.get("features").is_some_and(truthy);
    if !has_features {
        text = jsonc::set_property(&text, &["features"], &json!({})).ok_or_else(invalid)?;
    }
    for (id, options) in features {
        let path = ["features", id.as_str()];
        text = jsonc::set_property(&text, &path, options).ok_or_else(invalid)?;
    }
    Ok(std::fs::write(file, text)?)
}

/// `templates metadata`: the metadata in the manifest.
pub fn metadata(id: &str, oci: &Client) -> Result<Option<Value>> {
    let log = &oci.session.log;
    let Some(reference) = Reference::parse(id, Some(log))? else {
        return Ok(None);
    };
    let Some(manifest) = oci.manifest(&reference, None)? else {
        return Ok(None);
    };
    let metadata = manifest
        .json
        .pointer("/annotations/dev.containers.metadata");
    let metadata = metadata.and_then(Value::as_str).filter(|m| !m.is_empty());
    let Some(metadata) = metadata else {
        let id = &manifest.canonical_id;
        for text in [
            &format!("Template resolved to '{id}' but does not contain metadata on its manifest."),
            "Ask the Template owner to republish this Template to populate the manifest.",
        ] {
            log.write(text, Level::Warning);
        }
        return Ok(None);
    };
    let value = serde_json::from_str(metadata);
    value.map(Some).map_err(|e| Error::new(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::stringify;

    #[test]
    fn omits_paths() {
        let omitted = [".github/*".to_owned(), "a/b".into()];
        let is_omitted = |path| is_omitted(path, &omitted);
        assert!(is_omitted("./.github/"));
        assert!(is_omitted("./.github/x/y"));
        assert!(is_omitted("./a/b"));
        assert!(is_omitted("./README.md"));
        assert!(!is_omitted("./.githubx"));
        assert!(!is_omitted("./a/b/c"));
        assert!(!is_omitted("./a/README.md"));
    }

    #[test]
    fn finds_git_folders() {
        for path in [
            "./.git/hooks/x",
            ".git",
            "a/.GIT/config",
            "./.g\u{200c}it/config",
        ] {
            assert!(is_in_git_folder(path), "{path}");
        }
        for path in ["./.github/x", "./.gitignore", "./a.git", "./git/x"] {
            assert!(!is_in_git_folder(path), "{path}");
        }
    }

    #[test]
    fn defaults() {
        let metadata = json!({ "options": {
            "a": { "type": "string", "default": "x" },
            "b": { "type": "boolean", "default": true },
            "c": { "type": "boolean", "default": false },
            "d": { "type": "string", "default": "y" },
        }});
        let mut options = Obj::from_iter([("d".to_owned(), "z".into())]);
        add_defaults(&mut options, Some(&metadata));
        assert_eq!(
            stringify(&options.into()),
            r#"{"d":"z","a":"x","b":"true"}"#
        );
    }
}
