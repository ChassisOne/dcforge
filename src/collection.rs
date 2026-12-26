//! Packaging, publishing and documenting Features and Templates, ported from upstream's
//! `collectionCommonUtils`.

use crate::archive;
use crate::config::is_dockerfile_config;
use crate::error::{Error, Result};
use crate::js::{get_str, get_truthy, str_list, stringify, stringify_pretty, to_js_string, Obj};
use crate::jsonc;
use crate::log::{Level, Log};
use crate::oci::{self, Reference};
use crate::semver::Version;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Feature,
    Template,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Feature => "feature",
            Kind::Template => "template",
        }
    }

    fn metadata_file(self) -> String {
        format!("devcontainer-{}.json", self.name())
    }

    fn archive_name(self, id: &str) -> String {
        format!("devcontainer-{}-{id}.tgz", self.name())
    }
}

const COLLECTION_FILE: &str = "devcontainer-collection.json";
pub const FEATURE_LAYER: &str = "application/vnd.devcontainers.layer.v1+tar";
const COLLECTION_LAYER: &str = "application/vnd.devcontainers.collection.layer.v1+json";

struct Packaged {
    /// The name of the archive.
    archive_name: String,
    archive: Vec<u8>,
    metadata: Obj,
}

/// Archives everything in the folder. Returns `None` if something is missing, after logging it.
fn pack(folder: &Path, kind: Kind, log: &Log) -> Result<Option<Vec<Packaged>>> {
    let file = kind.metadata_file();
    if folder.join(&file).is_file() {
        let text = format!("Packaging single {}...", kind.name());
        log.write(&text, Level::Info);
        let packaged = pack_one(folder, None, kind, log)?;
        if let Some(packaged) = &packaged {
            let id = get_str(&packaged.metadata, "id").unwrap_or("");
            let text = format!("Packaged {} '{id}'", kind.name());
            log.write(&text, Level::Info);
        }
        return Ok(packaged.map(|p| vec![p]));
    }
    let text = format!("Packaging {} collection...", kind.name());
    log.write(&text, Level::Info);
    let mut result = Vec::new();
    for name in names(folder)? {
        let text = format!("Processing {}: {name}...", kind.name());
        log.write(&text, Level::Info);
        if name.starts_with('.') {
            continue;
        }
        let folder = folder.join(&name);
        if !folder.join(&file).is_file() {
            let kind = kind.name();
            let text = format!("(!) WARNING: {kind} '{name}' is missing a {file}. Skipping... ");
            log.write(&text, Level::Warning);
            continue;
        }
        match pack_one(&folder, Some(&name), kind, log)? {
            Some(packaged) => result.push(packaged),
            None => return Ok(None),
        }
    }
    if result.is_empty() {
        return Ok(None);
    }
    let text = format!("Packaged {} {}s!", result.len(), kind.name());
    log.write(&text, Level::Info);
    Ok(Some(result))
}

fn names(folder: &Path) -> Result<Vec<String>> {
    let entries =
        std::fs::read_dir(folder).map_err(|e| Error::open(&e, &folder.display().to_string()))?;
    let mut names = Vec::new();
    for entry in entries {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// The `name` is that of the folder in a collection.
fn pack_one(folder: &Path, name: Option<&str>, kind: Kind, log: &Log) -> Result<Option<Packaged>> {
    let file = kind.metadata_file();
    let mut content = std::fs::read(folder.join(&file))?;
    let metadata = jsonc::parse(&String::from_utf8_lossy(&content));
    let mut metadata = metadata.and_then(object).unwrap_or_default();
    let changed = match kind {
        Kind::Feature => {
            if let (Some(name), false) = (name, folder.join("install.sh").is_file()) {
                log.error(&format!("Feature '{name}' is missing an install.sh"));
                return Ok(None);
            }
            add_current_id(&mut metadata)
        }
        Kind::Template => {
            if !add_template_properties(folder, &mut metadata, log)? {
                return Ok(None);
            }
            true
        }
    };
    if changed {
        content = stringify_pretty(&metadata.clone().into(), 4).into_bytes();
    }
    let required = ["id", "version", "name"];
    if required.iter().any(|p| get_truthy(&metadata, p).is_none()) {
        let name = name.map(|n| format!(" '{n}'")).unwrap_or_default();
        log.error(&format!(
            "{}{name} is missing one of the following required properties in its {file}: 'id', 'version', 'name'.",
            kind.name()
        ));
        return Ok(None);
    }
    let id = get_truthy(&metadata, "id").map(to_js_string);
    Ok(Some(Packaged {
        archive_name: kind.archive_name(name.or(id.as_deref()).unwrap_or("")),
        archive: archive::create(folder, (&file, &content))?,
        metadata,
    }))
}

fn object(value: Value) -> Option<Obj> {
    match value {
        Value::Object(o) => Some(o),
        _ => None,
    }
}

/// Features with former names also have their current one, to tell which one was used.
fn add_current_id(metadata: &mut Obj) -> bool {
    let has_legacy_ids = !str_list(metadata.get("legacyIds")).is_empty();
    if let (true, Some(id)) = (has_legacy_ids, metadata.get("id").cloned()) {
        metadata.insert("currentId".into(), id);
    }
    has_legacy_ids
}

/// The files in the folder, those of a folder before its subfolders.
fn files(folder: &Path, prefix: &str, result: &mut Vec<String>) -> Result<()> {
    let mut folders = Vec::new();
    for name in names(folder)? {
        let path = folder.join(&name);
        if path.metadata()?.is_dir() {
            folders.push((path, format!("{prefix}{name}/")));
        } else {
            result.push(format!("{prefix}{name}"));
        }
    }
    folders
        .iter()
        .try_for_each(|(path, prefix)| files(path, prefix, result))
}

fn add_template_properties(folder: &Path, metadata: &mut Obj, log: &Log) -> Result<bool> {
    let paths = [".devcontainer.json", ".devcontainer/devcontainer.json"];
    let Some(path) = paths.iter().map(|p| folder.join(p)).find(|p| p.is_file()) else {
        log.error("Template is missing a devcontainer.json");
        return Ok(false);
    };
    let config = jsonc::parse(&String::from_utf8_lossy(&std::fs::read(&path)?));
    let config = config.and_then(object).unwrap_or_default();
    let kind = if config.contains_key("image") {
        "image"
    } else if is_dockerfile_config(&config) {
        "dockerfile"
    } else if config.contains_key("dockerComposeFile") {
        "dockerCompose"
    } else {
        let path = path.display();
        log.error(&format!("Dev container config ({path}) is missing one of \"image\", \"dockerFile\" or \"dockerComposeFile\" properties."));
        return Ok(false);
    };
    let mut names = Vec::new();
    files(folder, "", &mut names)?;
    let features = config.get("features").and_then(Value::as_object);
    let mut feature_ids = Vec::new();
    for id in features.into_iter().flat_map(Obj::keys) {
        feature_ids.extend(Reference::parse(id, Some(log))?.map(|r| r.resource));
    }
    metadata.insert("type".into(), kind.into());
    metadata.insert("files".into(), names.clone().into());
    metadata.insert("fileCount".into(), names.len().into());
    metadata.insert("featureIds".into(), feature_ids.into());
    // Tools show these, for which the name of the only file in a folder is better.
    let optional = metadata
        .get_mut("optionalPaths")
        .and_then(Value::as_array_mut);
    for path in optional.into_iter().flatten() {
        let text = path.as_str().unwrap_or("");
        let Some(prefix) = text.strip_suffix("/*").filter(|p| !p.is_empty()) else {
            continue;
        };
        let mut inside = names.iter().filter(|n| n.starts_with(prefix));
        if let (Some(file), None) = (inside.next(), inside.next()) {
            *path = file.clone().into();
        }
    }
    Ok(true)
}

/// The content of `devcontainer-collection.json`.
fn collection(kind: Kind, packaged: &[Packaged]) -> String {
    let metadata: Vec<_> = packaged.iter().map(|p| p.metadata.clone()).collect();
    let mut result = Obj::new();
    let source = json!({ "source": "devcontainer-cli" });
    result.insert("sourceInformation".into(), source);
    result.insert(format!("{}s", kind.name()), metadata.into());
    stringify_pretty(&result.into(), 4)
}

fn pack_all(folder: &str, kind: Kind, log: &Log) -> Result<Option<Vec<Packaged>>> {
    let packaged = pack(Path::new(folder), kind, log)?;
    if packaged.is_none() {
        log.error(&format!("Failed to package {}s", kind.name()));
    }
    Ok(packaged)
}

fn check_target(folder: &str) -> Result<()> {
    if Path::new(folder).is_dir() {
        return Ok(());
    }
    let text = format!("Target folder '{folder}' does not exist");
    Err(Error::new(text))
}

/// `features package` and `templates package`, with absolute paths.
pub fn package(kind: Kind, target: &str, output: &str, clean: bool, log: &Log) -> Result<bool> {
    check_target(target)?;
    let output = PathBuf::from(output);
    if output.is_dir() {
        if !clean {
            let output = output.display();
            log.error(&format!("(!) ERR: Output directory '{output}' already exists. Manually delete, or pass '-f' to continue."));
            return Ok(false);
        }
        std::fs::remove_dir_all(&output)?;
    }
    std::fs::create_dir_all(&output)?;
    let Some(packaged) = pack_all(target, kind, log)? else {
        return Ok(false);
    };
    for package in &packaged {
        std::fs::write(output.join(&package.archive_name), &package.archive)?;
    }
    std::fs::write(output.join(COLLECTION_FILE), collection(kind, &packaged))?;
    Ok(true)
}

/// The tags for a version that have to change, like `1`, `1.2`, `1.2.3` and `latest`. `None` if the
/// version exists.
fn semantic_tags(version: &str, published: &[String], log: &Log) -> Result<Option<Vec<String>>> {
    if published.iter().any(|t| t == version) {
        let text = format!("(!) WARNING: Version {version} already exists, skipping {version}...");
        log.write(&text, Level::Warning);
        return Ok(None);
    }
    let parsed = Version::parse(version).ok_or_else(|| {
        let text = format!(
            "(!) ERR: Version {version} is not a valid semantic version, skipping {version}..."
        );
        Error::new(text)
    })?;
    let versions: Vec<_> = published.iter().filter_map(|t| Version::parse(t)).collect();
    let is_latest = |range: &str| {
        let matching = versions.iter().filter(|v| v.satisfies(range));
        matching.max().map_or(true, |max| parsed > *max)
    };
    let major = parsed.major().to_string();
    let minor = format!("{major}.{}", parsed.minor());
    let tags = [
        (is_latest(&major), major.as_str()),
        (is_latest(&minor), &minor),
        (true, version),
        (is_latest("x"), "latest"),
    ];
    let tags = tags.into_iter().filter(|t| t.0).map(|t| t.1.to_owned());
    Ok(Some(tags.collect()))
}

/// The arguments of `publish`.
pub struct Destination {
    pub registry: String,
    pub namespace: String,
}

impl Destination {
    fn reference(&self, id: &str, kind: Kind, oci: &oci::Client) -> Result<Reference> {
        let resource = format!("{}/{}/{id}", self.registry, self.namespace);
        Reference::parse(&resource, Some(&oci.session.log))?.ok_or_else(|| {
            let kind = match kind {
                Kind::Feature => "Feature",
                Kind::Template => "Template",
            };
            let text = format!("(!) Could not parse provided {kind} identifier: '{resource}'");
            Error::new(text)
        })
    }
}

/// Publishes the archive with the tags its version needs. Returns the tags and the digest, or
/// `None` if the version was there already.
fn publish_archive(
    kind: Kind,
    reference: &Reference,
    version: &str,
    package: &Packaged,
    oci: &oci::Client,
) -> Result<Option<(Vec<String>, String)>> {
    let log = &oci.session.log;
    let resource = &reference.resource;
    let failed = || Error::new(format!("(!) ERR: Failed to publish '{resource}'"));
    log.write("Fetching published versions...", Level::Info);
    let published = oci.tags(reference).ok_or_else(failed)?;
    let Some(tags) = semantic_tags(version, &published, log)? else {
        return Ok(None);
    };
    log.write(
        &format!("Publishing tags: {}...", tags.join(",")),
        Level::Info,
    );
    let mut annotations = Obj::new();
    let metadata = stringify(&package.metadata.clone().into());
    annotations.insert("dev.containers.metadata".into(), metadata.into());
    if reference.registry == "ghcr.io" {
        let kind = format!("devcontainer_{}", kind.name());
        annotations.insert("com.github.package.type".into(), kind.into());
    }
    let layer = oci::Layer {
        media_type: FEATURE_LAYER,
        title: &package.archive_name,
        content: &package.archive,
    };
    let digest = oci.push(reference, &layer, Some(annotations), &tags)?;
    let text = format!("Published {}: '{}'", kind.name(), reference.id);
    log.write(&text, Level::Info);
    Ok(Some((tags, digest)))
}

/// `features publish` and `templates publish`. Returns what was published by ID.
pub fn publish(
    kind: Kind,
    target: &str,
    destination: &Destination,
    oci: &oci::Client,
) -> Result<Option<Value>> {
    let log = &oci.session.log;
    check_target(target)?;
    let Some(packaged) = pack_all(target, kind, log)? else {
        return Ok(None);
    };
    let mut result = Obj::new();
    for package in &packaged {
        let text = |name| get_truthy(&package.metadata, name).map(to_js_string);
        let id = text("id").unwrap_or_default();
        let version = text("version").unwrap_or_default();
        log.write(&format!("Processing {}: {id}...", kind.name()), Level::Info);
        if package.archive_name != kind.archive_name(&id) {
            let name = &package.archive_name;
            return Err(Error::new(format!(
                "(!) ERR: The folder of the {} '{id}' has another name ({name}).",
                kind.name()
            )));
        }
        let publish = |id: &str| {
            let reference = destination.reference(id, kind, oci)?;
            publish_archive(kind, &reference, &version, package, oci)
        };
        let mut entry = Obj::new();
        if let Some((tags, digest)) = publish(&id)? {
            entry.insert("publishedTags".into(), tags.into());
            entry.insert("digest".into(), digest.into());
            entry.insert("version".into(), version.clone().into());
            let legacy_ids = match kind {
                Kind::Feature => str_list(package.metadata.get("legacyIds")),
                Kind::Template => Vec::new(),
            };
            let mut published = Vec::new();
            for id in legacy_ids {
                log.write(&format!("Processing legacyId: '{id}'..."), Level::Info);
                if publish(&id)?.is_some() {
                    published.push(id);
                }
            }
            if !published.is_empty() {
                entry.insert("publishedLegacyIds".into(), published.into());
            }
        }
        result.insert(id, entry.into());
    }
    log.write("Publishing collection metadata...", Level::Info);
    let reference = Reference::collection(&destination.registry, &destination.namespace)?;
    let reference = reference.ok_or_else(|| {
        Error::new(format!(
            "(!) Could not parse provided collection identifier with registry '{}' and namespace '{}'",
            destination.registry, destination.namespace
        ))
    })?;
    let mut annotations = None;
    if reference.registry == "ghcr.io" {
        let mut values = Obj::new();
        let kind = "devcontainer_collection".into();
        values.insert("com.github.package.type".into(), kind);
        annotations = Some(values);
    }
    let content = collection(kind, &packaged);
    let layer = oci::Layer {
        media_type: COLLECTION_LAYER,
        title: COLLECTION_FILE,
        content: content.as_bytes(),
    };
    oci.push(&reference, &layer, annotations, &["latest".to_owned()])?;
    log.write("Published collection metadata.", Level::Info);
    Ok(Some(result.into()))
}

const FEATURE_README: &str = "
# #{Name}

#{Description}

## Example Usage

```json
\"features\": {
    \"#{Registry}/#{Namespace}/#{Id}:#{Version}\": {}
}
```

#{OptionsTable}
#{Customizations}
#{Notes}

---

_Note: This file was auto-generated from the [devcontainer-feature.json](#{RepoUrl}).  Add additional notes to a `NOTES.md`._
";

const TEMPLATE_README: &str = "
# #{Name}

#{Description}

#{OptionsTable}

#{Notes}

---

_Note: This file was auto-generated from the [devcontainer-template.json](#{RepoUrl}).  Add additional notes to a `NOTES.md`._
";

/// The arguments of `generate-docs`.
pub struct Documentation {
    pub folder: String,
    pub registry: String,
    pub namespace: String,
    pub github_owner: String,
    pub github_repo: String,
}

/// `features generate-docs` and `templates generate-docs`: writes the README of each one.
pub fn generate_docs(kind: Kind, options: &Documentation, log: &Log) -> Result<bool> {
    let base = Path::new(&options.folder);
    let file = kind.metadata_file();
    for name in names(base)? {
        if name.starts_with('.') {
            continue;
        }
        let folder = base.join(&name);
        let readme = folder.join("README.md");
        let text = format!("Generating {}...", readme.display());
        log.write(&text, Level::Info);
        let path = folder.join(&file);
        let Ok(content) = std::fs::read(&path) else {
            let path = path.display();
            let text = format!("(!) Warning: {file} not found at path '{path}'. Skipping...");
            log.write(&text, Level::Warning);
            continue;
        };
        let metadata = jsonc::parse(&String::from_utf8_lossy(&content)).and_then(object);
        let metadata = metadata.filter(|m| get_truthy(m, "id").is_some());
        let Some(metadata) = metadata else {
            log.error(&format!("{file} for '{name}' does not contain an 'id'"));
            continue;
        };
        let notes = std::fs::read(folder.join("NOTES.md")).unwrap_or_default();
        let notes = String::from_utf8_lossy(&notes);
        let content = documentation(kind, options, &name, &metadata, &notes);
        // Not into the target of a link.
        if readme.symlink_metadata().is_ok() {
            std::fs::remove_file(&readme)?;
        }
        std::fs::write(&readme, content)?;
    }
    Ok(true)
}

fn documentation(
    kind: Kind,
    docs: &Documentation,
    folder: &str,
    metadata: &Obj,
    notes: &str,
) -> String {
    let text = |name: &str| get_truthy(metadata, name).map(to_js_string);
    let id = text("id").unwrap_or_default();
    let version = text("version").unwrap_or_else(|| "latest".into());
    let file = kind.metadata_file();
    let url = if docs.github_owner.is_empty() || docs.github_repo.is_empty() {
        file
    } else {
        let base = docs.folder.strip_prefix("./").unwrap_or(&docs.folder);
        let (owner, repo) = (&docs.github_owner, &docs.github_repo);
        format!("https://github.com/{owner}/{repo}/blob/main/{base}/{folder}/{file}")
    };
    let extensions = metadata.get("customizations");
    let extensions = extensions.and_then(|c| c.pointer("/vscode/extensions"));
    let extensions = str_list(extensions);
    let customizations = if extensions.is_empty() {
        String::new()
    } else {
        let list: Vec<_> = extensions.iter().map(|e| format!("- `{e}`")).collect();
        let list = list.join("\n");
        format!("\n## Customizations\n\n### VS Code Extensions\n\n{list}\n")
    };
    let mut header = String::new();
    let legacy_ids = str_list(metadata.get("legacyIds"));
    let is_deprecated = get_truthy(metadata, "deprecated").is_some();
    if is_deprecated || !legacy_ids.is_empty() {
        header += "### **IMPORTANT NOTE**\n";
    }
    if is_deprecated {
        header += "- **This Feature is deprecated, and will no longer receive any further updates/support.**\n";
    }
    if !legacy_ids.is_empty() {
        let ids: Vec<_> = legacy_ids.iter().map(|id| format!("'{id}'")).collect();
        let ids = ids.join(", ");
        header += &format!("- **Ids used to publish this Feature in the past - {ids}**\n");
    }
    let name = text("name").map_or_else(|| id.clone(), |name| format!("{name} ({id})"));
    let template = match kind {
        Kind::Feature => FEATURE_README,
        Kind::Template => TEMPLATE_README,
    };
    let values = [
        ("#{Id}", id.as_str()),
        ("#{Name}", &name),
        ("#{Description}", &text("description").unwrap_or_default()),
        ("#{OptionsTable}", &options_table(metadata)),
        ("#{Notes}", notes),
        ("#{RepoUrl}", &url),
        ("#{Registry}", &docs.registry),
        ("#{Namespace}", &docs.namespace),
        ("#{Version}", version.split('.').next().unwrap_or("")),
        ("#{Customizations}", &customizations),
    ];
    header + &fill(template, &values)
}

/// Replaces the placeholders, but not those in the values.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut result = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("#{") {
        let (before, after) = rest.split_at(start);
        result += before;
        match values.iter().find(|v| after.starts_with(v.0)) {
            Some((name, value)) => {
                result += value;
                rest = &after[name.len()..];
            }
            None => {
                result += "#{";
                rest = &after[2..];
            }
        }
    }
    result + rest
}

fn options_table(metadata: &Obj) -> String {
    let Some(options) = metadata.get("options").and_then(Value::as_object) else {
        return String::new();
    };
    let row = |(name, option): (&String, &Value)| {
        let empty = Obj::new();
        let option = option.as_object().unwrap_or(&empty);
        let text = |name| get_truthy(option, name).map_or_else(|| "-".to_owned(), to_js_string);
        let default = match option.get("default") {
            Some(Value::String(s)) if s.is_empty() => "-".to_owned(),
            Some(value) => to_js_string(value),
            None => "undefined".to_owned(),
        };
        format!(
            "| {name} | {} | {} | {default} |",
            text("description"),
            text("type")
        )
    };
    let rows: Vec<_> = options.iter().map(row).collect();
    format!(
        "## Options\n\n| Options Id | Description | Type | Default Value |\n|-----|-----|-----|-----|\n{}",
        rows.join("\n")
    )
}
