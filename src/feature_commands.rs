//! The commands about Features and their versions: `outdated`, `upgrade`, `features info` and
//! `features resolve-dependencies`.

use crate::config::{Config, Location};
use crate::error::{Error, Result};
use crate::feature_order::installation_order;
use crate::features::{self, id_without_version, Resolver, Source, UserFeature};
use crate::js::{get_str, stringify, stringify_pretty, Obj};
use crate::lockfile::{self, Lockfile};
use crate::log::{Level, Log};
use crate::oci::{self, Reference};
use crate::paths;
use crate::semver::Version;
use regex::{NoExpand, Regex};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use std::path::Path;

fn print(text: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}")?;
    Ok(stdout.flush()?)
}

/// The configuration and its path.
fn load(location: &Location) -> Result<(Config, String)> {
    let config = location.load()?.ok_or_else(|| location.not_found())?.config;
    let path = config.path().unwrap_or("").to_owned();
    Ok((config, path))
}

/// The versions of a Feature.
fn versions(id: &str, lockfile: Option<&Lockfile>, oci: &oci::Client) -> Result<Option<Obj>> {
    // Others don't have versions.
    let Some(reference) = Reference::parse(id, None)? else {
        return Ok(None);
    };
    let mut available = oci.versions(&reference).unwrap_or_default();
    available.reverse();
    let latest = available.first().map(|v| v.1.clone());
    let locked = lockfile.map_or(Ok(None), |l| l.version(id))?;
    let locked = locked.map(str::to_owned);
    let wanted = match reference.tag.as_deref().filter(|t| !t.is_empty()) {
        Some("latest") => latest.clone(),
        Some(tag) => {
            let matching = available.iter().find(|v| v.0.satisfies(tag));
            matching.map(|v| v.1.clone())
        }
        None if locked.is_some() => locked.clone(),
        None => match oci.manifest(&reference, None)? {
            Some(manifest) => {
                let metadata = oci.metadata(&reference, &manifest)?;
                metadata.and_then(|m| get_str(&m, "version").map(str::to_owned))
            }
            None => None,
        },
    };
    let major = |version: &Option<String>| {
        let version = Version::parse(version.as_ref()?)?;
        Some(version.major().to_string())
    };
    let (wanted_major, latest_major) = (major(&wanted), major(&latest));
    let mut result = Obj::new();
    for (name, value) in [
        ("current", locked.or_else(|| wanted.clone())),
        ("wanted", wanted),
        ("wantedMajor", wanted_major),
        ("latest", latest),
        ("latestMajor", latest_major),
    ] {
        if let Some(value) = value {
            result.insert(name.into(), value.into());
        }
    }
    Ok(Some(result))
}

/// `devcontainer outdated`.
pub fn outdated(location: &Location, json: bool, oci: &oci::Client) -> Result<bool> {
    let (config, path) = load(location)?;
    let features = features::user_features(&config.config, &Obj::new()).unwrap_or_default();
    let lockfile = if features.is_empty() {
        None
    } else {
        Lockfile::read(&path)?
    };
    let versions: Vec<_> = std::thread::scope(|scope| {
        let start = |f: &UserFeature| {
            let (id, lockfile) = (f.id.clone(), lockfile.as_ref());
            scope.spawn(move || versions(&id, lockfile, oci))
        };
        let threads: Vec<_> = features.iter().map(start).collect();
        let join = |t: std::thread::ScopedJoinHandle<_>| t.join().expect("no panic");
        threads.into_iter().map(join).collect()
    });
    let mut result = Obj::new();
    for (feature, versions) in features.into_iter().zip(versions) {
        if let Some(versions) = versions? {
            result.insert(feature.id, versions.into());
        }
    }
    if json {
        let value = json!({ "features": result });
        let text = if std::io::stdout().is_terminal() {
            stringify_pretty(&value, 2)
        } else {
            stringify(&value)
        };
        print(&text)?;
        return Ok(true);
    }
    let mut rows = vec![["Feature", "Current", "Wanted", "Latest"].map(str::to_owned)];
    for (id, versions) in &result {
        let get = |name| versions.get(name).and_then(Value::as_str).unwrap_or("-");
        let id = id_without_version(id);
        rows.push([id, get("current"), get("wanted"), get("latest")].map(str::to_owned));
    }
    print(&table(&rows))?;
    Ok(true)
}

fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let widths: [usize; N] = std::array::from_fn(width);
    let line = |row: &[String; N]| {
        let cells = row.iter().zip(widths);
        let cells: Vec<_> = cells
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        cells.join("  ").trim_end().to_owned()
    };
    rows.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// `devcontainer upgrade`, which can also pin a Feature to a version.
pub fn upgrade(
    location: &Location,
    pinned: Option<(String, String)>,
    dry_run: bool,
    oci: &oci::Client,
) -> Result<bool> {
    let log = &oci.session.log;
    let (mut config, mut path) = load(location)?;
    if let Some((id, version)) = pinned {
        let text = format!("Updating '{id}' to '{version}' in devcontainer.json");
        log.write(&text, Level::Info);
        pin_version(&config.config, &path, &id, &version, log)?;
        (config, path) = load(location)?;
    }
    let root = location.workspace_folder.clone().unwrap_or_else(paths::cwd);
    let features = features::resolve(
        oci,
        &config.config,
        Some(&path),
        &root,
        &Obj::new(),
        lockfile::Mode::Ignore,
    )?;
    let features = features.ok_or_else(|| Error::described("Failed to update lockfile"))?;
    // Only the versions are needed.
    let _ = std::fs::remove_dir_all(&features.folder);
    let lockfile = lockfile::to_text(&lockfile::generate(&features.sets, |_| false));
    if dry_run {
        print(lockfile.trim_end())?;
    } else {
        let path = lockfile::path(&path);
        std::fs::write(&path, lockfile).map_err(|e| Error::open(&e, &path))?;
    }
    Ok(true)
}

/// Changes the version of a Feature in the configuration file.
fn pin_version(config: &Obj, path: &str, id: &str, version: &str, log: &Log) -> Result<()> {
    let Some(features) = config.get("features").and_then(Value::as_object) else {
        log.debug(&format!("No Features found in '{path}'."));
        return Ok(());
    };
    let name = id_without_version(id);
    let Some(current) = features.keys().find(|k| id_without_version(k) == name) else {
        return Ok(());
    };
    let text = std::fs::read(path).map_err(|e| Error::open(&e, path))?;
    let text = String::from_utf8_lossy(&text);
    let regex = Regex::new(current).or_else(|_| Regex::new(&regex::escape(current)));
    let regex = regex.expect("valid pattern");
    let new_id = format!("{name}:{version}");
    let updated = regex.replace_all(&text, NoExpand(&new_id));
    if updated != text {
        let message = format!("Updating config file: '{path}'");
        log.write(&message, Level::Info);
        std::fs::write(path, updated.as_bytes()).map_err(|e| Error::open(&e, path))?;
    }
    Ok(())
}

fn boxed(title: &str) -> String {
    let line = "─".repeat(title.chars().count());
    format!("┌{line}┐\n│\x1b[1m{title}\x1b[22m│\n└{line}┘")
}

/// `devcontainer features info`.
pub fn info(mode: &str, id: &str, json: bool, oci: &oci::Client) -> Result<bool> {
    let log = &oci.session.log;
    let shows = |part: &str| mode == part || mode == "verbose";
    let not_found = |text: &str| {
        print(if json { "{}" } else { text })?;
        Ok(false)
    };
    let Some(reference) = Reference::parse(id, Some(log))? else {
        // Upstream accidentally also prints the log level.
        let text = format!("Failed to parse Feature identifier '{id}'\n 5");
        print(if json { "{} 3" } else { &text })?;
        return Ok(false);
    };
    let Some(manifest) = oci.manifest(&reference, None)? else {
        return not_found(
            "No manifest found! If this manifest requires authentication, please login.",
        );
    };
    let mut result = Obj::new();
    if shows("manifest") {
        if json {
            result.insert("manifest".into(), manifest.json.clone());
            result.insert("canonicalId".into(), manifest.canonical_id.clone().into());
        } else {
            print(&boxed("Manifest"))?;
            print(&format!("{}\n", stringify_pretty(&manifest.json, 2)))?;
            print(&boxed("Canonical Identifier"))?;
            print(&format!("{}\n", manifest.canonical_id))?;
        }
    }
    if shows("tags") {
        let tags = oci.tags(&reference).unwrap_or_default();
        if tags.is_empty() {
            return not_found(&format!(
                "No published versions found for feature '{}'\n",
                reference.resource
            ));
        }
        if json {
            result.insert("publishedTags".into(), tags.into());
        } else {
            print(&boxed("Published Tags"))?;
            print(&tags.join("\n   "))?;
        }
    }
    if shows("dependencies") && !json {
        let text = format!("Building dependency graph for '{id}'...");
        log.write(&text, Level::Info);
        let feature = UserFeature {
            id: id.to_owned(),
            options: json!({}),
        };
        let graph = Resolver::new(oci, None, "").graph(&[feature], None)?;
        print(&boxed(
            "Dependency Tree (Render with https://mermaid.live/)",
        ))?;
        print(&graph.diagram())?;
    }
    if json {
        print(&stringify_pretty(&result.into(), 4))?;
    }
    Ok(true)
}

/// `devcontainer features resolve-dependencies`.
pub fn resolve_dependencies(folder: &str, oci: &oci::Client) -> Result<bool> {
    let log = &oci.session.log;
    let paths = [".devcontainer.json", ".devcontainer/devcontainer.json"];
    let mut paths = paths.map(|p| paths::resolve(folder, p)).into_iter();
    let path = paths
        .find(|p| Path::new(p).is_file())
        .unwrap_or_else(|| paths::resolve(folder, ".devcontainer/devcontainer.json"));
    let location = Location {
        workspace_folder: Some(folder.to_owned()),
        config_file: Some(path),
        ..Default::default()
    };
    let (config, path) = load(&location)?;
    let config = &config.config;
    let Some(features) = features::user_features(config, &Obj::new()) else {
        let text = format!("Could not parse features object in configuration '{path}'");
        log.error(&text);
        return Ok(false);
    };
    let mut resolver = Resolver::new(oci, Some(&path), folder);
    resolver.lockfile = Lockfile::read(&path)?;
    let mut graph = resolver.graph(&features, config.get("overrideFeatureInstallOrder"))?;
    print(&graph.diagram())?;
    let Some(order) = installation_order(&mut graph, log)? else {
        log.error("\x1b[1mNo viable installation order!\x1b[22m");
        return Ok(false);
    };
    let entry = |set: &features::FeatureSet| {
        let id = match &set.source {
            Source::Oci {
                reference,
                manifest,
            } => format!("{}@{}", reference.resource, manifest.digest),
            _ => set.user_id.clone(),
        };
        json!({ "id": id, "options": set.value() })
    };
    let order: Vec<_> = order.iter().map(entry).collect();
    print(&stringify_pretty(&json!({ "installOrder": order }), 2))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_tables() {
        let rows = [["a", "bcd", "e"], ["fgh", "i", "-"]].map(|r| r.map(str::to_owned));
        assert_eq!(table(&rows), "a    bcd  e\nfgh  i    -");
    }

    #[test]
    fn draws_boxes() {
        assert_eq!(boxed("ab"), "┌──┐\n│\x1b[1mab\x1b[22m│\n└──┘");
    }
}
