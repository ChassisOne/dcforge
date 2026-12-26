//! Known problems of Features that are published for all tools, ported from upstream's
//! `controlManifest.ts`, `featureAdvisories.ts` and `disallowedFeatures.ts`.

use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::features::{self, FeatureSet, Source};
use crate::http::{self, parse_url, Request};
use crate::js::{get_str, locale_compare, Obj};
use crate::jsonc;
use crate::log::{Level, Log};
use crate::{oci, paths};
use regex::Regex;
use serde_json::Value;
use std::cmp::Ordering;
use std::path::Path;
use std::time::{Duration, SystemTime};

const URL: &str = "https://containers.dev/static/devcontainer-control-manifest.json";
const EMPTY: &str = "{\n  \"disallowedFeatures\": [],\n  \"featureAdvisories\": []\n}";
const CACHE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Default)]
pub struct ControlManifest {
    disallowed: Vec<Obj>,
    advisories: Vec<Obj>,
}

impl ControlManifest {
    /// Reads the cached manifest and updates it if it is old.
    pub fn load(client: &http::Client, log: &Log) -> Result<Self> {
        let folder = paths::create_cache_folder()?;
        let path = Path::new(&folder).join("control-manifest.json");
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let cached = std::fs::read(&path).ok().filter(|c| !c.is_empty());
        let age = modified.map(|m| m.elapsed().unwrap_or_default());
        if let Some(cached) = cached.as_ref().filter(|_| age < Some(CACHE_TIMEOUT)) {
            return Ok(Self::parse(cached));
        }
        let mut request = Request::get(parse_url(URL)?).header("accept", "application/json");
        request.set_header("user-agent", Some("devcontainers-vscode".into()));
        let content = match client.fetch(&request, log) {
            Ok(content) => content,
            Err(e) => {
                log.error(&format!("Failed to fetch control manifest: {e}"));
                if let Some(cached) = cached {
                    // Don't try again right away.
                    let file = std::fs::File::options().append(true).open(&path)?;
                    file.set_modified(SystemTime::now())?;
                    return Ok(Self::parse(&cached));
                }
                EMPTY.into()
            }
        };
        let temporary = format!("{}-{}", path.display(), paths::unique_name());
        std::fs::write(&temporary, &content)?;
        std::fs::rename(&temporary, &path)?;
        Ok(Self::parse(&content))
    }

    fn parse(content: &[u8]) -> Self {
        let json = jsonc::parse(&String::from_utf8_lossy(content)).unwrap_or_default();
        let list = |name: &str, required: &[&str]| -> Vec<Obj> {
            let entries = json.get(name).and_then(Value::as_array).into_iter();
            let entries = entries.flatten().filter_map(Value::as_object);
            let is_valid = |e: &&Obj| {
                required
                    .iter()
                    .all(|k| e.get(*k).is_some_and(Value::is_string))
            };
            entries.filter(is_valid).cloned().collect()
        };
        ControlManifest {
            disallowed: list("disallowedFeatures", &["featureIdPrefix"]),
            advisories: list(
                "featureAdvisories",
                &[
                    "featureId",
                    "introducedInVersion",
                    "fixedInVersion",
                    "description",
                ],
            ),
        }
    }

    /// The entry that disallows a Feature.
    pub fn disallowed(&self, id: &str) -> Option<&Obj> {
        self.disallowed.iter().find(|entry| {
            let prefix = entry["featureIdPrefix"].as_str().unwrap_or("");
            let rest = id.strip_prefix(prefix);
            rest.is_some_and(|r| r.is_empty() || r.starts_with(['/', ':', '@']))
        })
    }

    /// The advisories for these IDs and versions.
    fn advisories(&self, features: &[(String, Option<String>)], log: &Log) -> String {
        let mut result = String::new();
        for (id, version) in features {
            let version = version.as_deref().unwrap_or("undefined");
            let Some(parsed) = parse_version(version) else {
                let text = format!("Unable to parse version for feature {id}: {version}");
                log.write(&text, Level::Warning);
                continue;
            };
            let mut lines = String::new();
            for advisory in &self.advisories {
                let get = |key| get_str(advisory, key).unwrap_or("");
                let (introduced, fixed) = (get("introducedInVersion"), get("fixedInVersion"));
                let versions = (parse_version(introduced), parse_version(fixed));
                let (Some(from), Some(to)) = versions else {
                    continue;
                };
                if get("featureId") == id
                    && compare_versions(&parsed, &from).is_ge()
                    && compare_versions(&parsed, &to).is_lt()
                {
                    let url = get_str(advisory, "documentationURL");
                    let url = url.map_or(String::new(), |u| format!(", see {u}"));
                    lines.push_str(&format!(
                        "\n  - {} (introduced in {introduced}, fixed in {fixed}{url})",
                        get("description")
                    ));
                }
            }
            if !lines.is_empty() {
                result.push_str(&format!("\n- {id}:{version}:{lines}"));
            }
        }
        result
    }
}

pub fn parse_version(version: &str) -> Option<Vec<u64>> {
    let regex = Regex::new(r"^'?v?([0-9]+(\.[0-9]+)*)").unwrap();
    let numbers = regex.captures(version)?.get(1)?.as_str().split('.');
    Some(numbers.map(|n| n.parse().unwrap_or(u64::MAX)).collect())
}

/// Missing numbers are the same as 0.
pub fn compare_versions(a: &[u64], b: &[u64]) -> Ordering {
    let number = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    let mut numbers = (0..a.len().max(b.len())).map(|i| number(a, i).cmp(&number(b, i)));
    numbers.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

pub fn log_advisories(sets: &[FeatureSet], client: &http::Client, log: &Log) -> Result<()> {
    let mut features: Vec<_> = sets
        .iter()
        .filter_map(|set| match &set.source {
            Source::Oci { reference, .. } => {
                let id = format!("{}/{}", reference.registry, reference.path);
                Some((id, set.version().map(str::to_owned)))
            }
            _ => None,
        })
        .collect();
    if features.is_empty() {
        return Ok(());
    }
    features.sort_by(|a, b| locale_compare(&a.0, &b.0));
    let manifest = ControlManifest::load(client, log)?;
    if manifest.advisories.is_empty() {
        return Ok(());
    }
    let advisories = manifest.advisories(&features, log);
    if !advisories.is_empty() {
        let line = "-".repeat(107);
        log.write(
            &format!(
                "\n\n{line}\nFEATURE ADVISORIES:{advisories}\n\nIt is recommended that you update \
                 your configuration to versions of these features with the fixes applied.\n{line}\n\n"
            ),
            Level::Warning,
        );
    }
    Ok(())
}

/// Fails if a Feature is known to have problems, after stopping the container using it.
pub fn ensure_no_disallowed_features(
    config: &Obj,
    additional_features: &Obj,
    id_labels: Option<&[String]>,
    docker: &Docker,
    oci: &oci::Client,
) -> Result<()> {
    let Some(features) = features::user_features(config, additional_features) else {
        return Ok(());
    };
    let manifest = ControlManifest::load(&oci.session.client, &docker.log)?;
    let mut features = features.into_iter();
    let find = |f: features::UserFeature| manifest.disallowed(&f.id).map(|entry| (f.id, entry));
    let Some((id, entry)) = features.find_map(find) else {
        return Ok(());
    };
    let container = id_labels
        .map(|labels| docker.find_container(labels))
        .transpose()?;
    let container = container.flatten();
    let running = container.filter(|c| c["State"]["Status"] == "running");
    if let Some(container) = &running {
        docker.capture(&["stop", "-t", "0", docker::id(container)])?;
    }
    let stopped = running.map_or("", |_| " The existing dev container was stopped.");
    let url = get_str(entry, "documentationURL");
    let more = url.map_or(String::new(), |u| format!(" See {u} to learn more."));
    let mut error = Error::described(format!("Cannot use the '{id}' Feature since it was reported to be problematic. Please remove this Feature from your configuration and rebuild any dev container using it before continuing.{stopped}{more}"));
    let mut data = Obj::new();
    data.insert("disallowedFeatureId".into(), id.into());
    data.insert("didStopContainer".into(), (!stopped.is_empty()).into());
    if let Some(url) = url {
        data.insert("learnMoreUrl".into(), url.into());
    }
    error.data = Some(Box::new(data));
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Format;

    // From upstream's disallowedFeatures.test.ts and featureAdvisories.test.ts.
    #[test]
    fn finds_entries() {
        let manifest = ControlManifest::parse(
            br#"{
                "disallowedFeatures": [{"featureIdPrefix": "example.io/test/node"}, {"x": 1}],
                "featureAdvisories": [{
                    "featureId": "a/b", "introducedInVersion": "1.0.7",
                    "fixedInVersion": "1.1.10", "description": "Bad", "documentationURL": "u"
                }]
            }"#,
        );
        for id in ["", ":1", "/js", "@sha256:1"] {
            assert!(manifest
                .disallowed(&format!("example.io/test/node{id}"))
                .is_some());
        }
        for id in [
            "example.io/test/nodej",
            "example.io/test",
            "x/example.io/test/node",
        ] {
            assert!(manifest.disallowed(id).is_none());
        }
        let log = Log::new(Level::Error, Format::Text, Vec::new());
        let find =
            |version: &str| manifest.advisories(&[("a/b".into(), Some(version.into()))], &log);
        let expected = "\n- a/b:1.0.7:\n  - Bad (introduced in 1.0.7, fixed in 1.1.10, see u)";
        assert_eq!(find("1.0.7"), expected);
        assert!(!find("1.1.9").is_empty());
        for version in ["1.0.6", "1.1.10", "1.2", "x"] {
            assert!(find(version).is_empty(), "{version}");
        }
        assert!(manifest
            .advisories(&[("a/c".into(), Some("1.0.7".into()))], &log)
            .is_empty());
    }
}
