//! Finding and downloading Features, ported from upstream's `containerFeaturesConfiguration.ts`.

use crate::control_manifest::log_advisories;
use crate::error::{Error, Result};
use crate::feature_order::{installation_order, Graph};
use crate::http::{display_url, parse_url, Request};
use crate::js::{get_str, get_truthy, stringify_pretty, Obj};
use crate::lockfile::{self, Lockfile};
use crate::log::{Level, Log};
use crate::oci::{self, sha256, Manifest, Reference};
use crate::{archive, jsonc, paths, UPSTREAM_VERSION};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FEATURE_FILE: &str = "devcontainer-feature.json";
const V1_FEATURES_FILE: &str = "devcontainer-features.json";
const V1_ASSET_NAME: &str = "devcontainer-features.tgz";
const COLLECTION: &str = "ghcr.io/devcontainers/features";

/// A Feature with its options as in devcontainer.json.
#[derive(Clone, Debug, PartialEq)]
pub struct UserFeature {
    pub id: String,
    pub options: Value,
}

/// Where a Feature comes from.
#[derive(Clone, Debug)]
pub enum Source {
    Oci {
        reference: Reference,
        manifest: Arc<Manifest>,
    },
    Tarball {
        uri: String,
    },
    File {
        path: String,
    },
    /// Deprecated.
    GitHub {
        owner: String,
        repo: String,
        tag: Option<String>,
    },
}

/// A Feature and what is known about its origin.
#[derive(Clone, Debug)]
pub struct FeatureSet {
    pub source: Source,
    /// The ID in the configuration.
    pub user_id: String,
    /// The metadata and upstream's internal properties.
    pub feature: Obj,
    pub internal_version: Option<&'static str>,
    pub computed_digest: Option<String>,
}

/// Removes the tag or digest.
pub fn id_without_version(id: &str) -> &str {
    let name = id.rfind('/').map_or(0, |i| i + 1);
    // The first delimiter that has no slash after it.
    let delimiter = id[name..].find([':', '@']);
    delimiter.map_or(id, |i| &id[..name + i])
}

impl FeatureSet {
    fn new(source: Source, user_id: &str, feature: Value) -> Self {
        let Value::Object(feature) = feature else {
            unreachable!()
        };
        FeatureSet {
            source,
            user_id: user_id.to_owned(),
            feature,
            internal_version: None,
            computed_digest: None,
        }
    }

    pub fn id(&self) -> &str {
        get_str(&self.feature, "id").unwrap_or("undefined")
    }

    pub fn version(&self) -> Option<&str> {
        get_str(&self.feature, "version")
    }

    /// The configured value: `true`, a version, or an object with options.
    pub fn value(&self) -> &Value {
        self.feature.get("value").unwrap_or(&Value::Null)
    }

    pub fn user_id_without_version(&self) -> &str {
        match self.source {
            Source::Oci { .. } => id_without_version(&self.user_id),
            Source::GitHub { .. } => self.user_id.split('@').next().unwrap_or(""),
            _ => &self.user_id,
        }
    }

    pub fn to_json(&self) -> Value {
        let user_id = &self.user_id;
        let source = match &self.source {
            Source::Oci {
                reference,
                manifest,
            } => json!({
                "type": "oci",
                "manifest": manifest.json,
                "manifestDigest": manifest.digest,
                "featureRef": reference.to_json(),
                "userFeatureId": user_id,
                "userFeatureIdWithoutVersion": self.user_id_without_version(),
            }),
            Source::Tarball { uri } => json!({
                "type": "direct-tarball",
                "tarballUri": uri,
                "userFeatureId": user_id,
            }),
            Source::File { path } => json!({
                "type": "file-path",
                "resolvedFilePath": path,
                "userFeatureId": user_id,
            }),
            Source::GitHub { owner, repo, tag } => {
                let mut source = json!({
                    "type": "github-repo",
                    "apiUri": github_api_uri(owner, repo, tag.as_deref()),
                    "unauthenticatedUri": github_uri(owner, repo, tag.as_deref()),
                    "owner": owner,
                    "repo": repo,
                });
                let object = source.as_object_mut().unwrap();
                if let Some(tag) = tag {
                    object.insert("tag".into(), tag.clone().into());
                }
                object.insert("isLatest".into(), tag.is_none().into());
                object.insert("userFeatureId".into(), user_id.clone().into());
                let without_version = self.user_id_without_version();
                object.insert("userFeatureIdWithoutVersion".into(), without_version.into());
                source
            }
        };
        let mut result = json!({ "sourceInformation": source, "features": [self.feature] });
        let object = result.as_object_mut().unwrap();
        if let Some(version) = self.internal_version {
            object.insert("internalVersion".into(), version.into());
        }
        if let Some(digest) = &self.computed_digest {
            object.insert("computedDigest".into(), digest.clone().into());
        }
        result
    }
}

fn github_api_uri(owner: &str, repo: &str, tag: Option<&str>) -> String {
    let release = tag.map_or("latest".into(), |t| format!("tags/{t}"));
    format!("https://api.github.com/repos/{owner}/{repo}/releases/{release}")
}

fn github_uri(owner: &str, repo: &str, tag: Option<&str>) -> String {
    let release = tag.map_or("latest/download".into(), |t| format!("download/{t}"));
    format!("https://github.com/{owner}/{repo}/releases/{release}")
}

/// The Features in installation order and where they have been downloaded to.
#[derive(Debug)]
pub struct FeaturesConfig {
    pub sets: Vec<FeatureSet>,
    pub folder: String,
}

impl FeaturesConfig {
    pub fn to_json(&self) -> Value {
        let sets: Vec<_> = self.sets.iter().map(FeatureSet::to_json).collect();
        json!({ "featureSets": sets, "dstFolder": self.folder })
    }
}

/// The configured Features, `None` without any.
pub fn user_features(config: &Obj, additional: &Obj) -> Option<Vec<UserFeature>> {
    let configured = config.get("features").and_then(Value::as_object);
    let new = |(id, options): (&String, &Value)| UserFeature {
        id: id.clone(),
        options: options.clone(),
    };
    let mut result: Vec<_> = configured.into_iter().flatten().map(new).collect();
    let is_new = |id: &str| !configured.is_some_and(|c| c.contains_key(id));
    result.extend(additional.iter().filter(|f| is_new(f.0)).map(new));
    (!result.is_empty()).then_some(result)
}

/// Features that are now options of others.
fn merged_feature(id: &str) -> Option<(&'static str, &'static str)> {
    Some(match id {
        "gradle" => ("java", "installGradle"),
        "maven" => ("java", "installMaven"),
        "jupyterlab" => ("python", "installJupyterlab"),
        _ => return None,
    })
}

fn update_merged_features(features: Vec<UserFeature>, log: &Log) -> Vec<UserFeature> {
    let (merged, mut result): (Vec<_>, Vec<_>) = features
        .into_iter()
        .partition(|f| merged_feature(&f.id).is_some());
    for UserFeature { id, .. } in merged {
        let (target, option) = merged_feature(&id).unwrap();
        log.write(&format!("(!) WARNING: Using the deprecated '{id}' Feature. It is now part of the '{target}' Feature. See https://github.com/devcontainers/features/tree/main/src/{target}#options for the updated Feature."), Level::Warning);
        let new_id = format!("{COLLECTION}/{target}");
        let is_target = |f: &&mut UserFeature| {
            let rest = f.id.strip_prefix(&new_id);
            f.id == target || rest.is_some_and(|r| r.is_empty() || r.starts_with(':'))
        };
        match result.iter_mut().find(is_target) {
            Some(feature) => {
                let mut options = match &feature.options {
                    Value::Object(o) => o.clone(),
                    Value::String(version) => Obj::from_iter([("version".into(), json!(version))]),
                    _ => Obj::new(),
                };
                options.insert(option.into(), true.into());
                feature.options = options.into();
            }
            None => result.push(UserFeature {
                id: format!("{new_id}:1"),
                options: json!({ option: true }),
            }),
        }
    }
    result
}

/// The new ID for the shorthand of a Feature that had been part of the tools.
fn updated_id(id: &str, log: Option<&Log>) -> String {
    let warn = |text: String| {
        if let Some(log) = log {
            log.write(
                &format!("(!) WARNING: {text} for the updated Feature."),
                Level::Warning,
            );
        }
    };
    let docs = "https://github.com/devcontainers/features/tree/main/src";
    let new_name = match id {
        "aws-cli"
        | "azure-cli"
        | "desktop-lite"
        | "docker-in-docker"
        | "docker-from-docker"
        | "dotnet"
        | "git"
        | "git-lfs"
        | "github-cli"
        | "java"
        | "kubectl-helm-minikube"
        | "node"
        | "powershell"
        | "python"
        | "ruby"
        | "rust"
        | "sshd"
        | "terraform" => id,
        "golang" => "go",
        "common" => "common-utils",
        _ => {
            if let Some((target, _)) = merged_feature(id) {
                warn(format!("Falling back to the deprecated '{id}' Feature. It is now part of the '{target}' Feature. See {docs}/{target}#options"));
            }
            return id.to_owned();
        }
    };
    warn(format!(
        "Using the deprecated '{id}' Feature. See {docs}/{new_name}#example-usage"
    ));
    // Pinned to avoid breaking changes.
    format!("{COLLECTION}/{new_name}:1")
}

fn is_local(id: &str) -> bool {
    ["./", "../", "/"].iter().any(|p| id.starts_with(p))
}

fn is_feature_name(name: &str) -> bool {
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Where to look for Features.
pub struct Resolver<'a> {
    pub oci: &'a oci::Client,
    pub config_path: Option<&'a str>,
    pub workspace_root: &'a str,
    pub lockfile: Option<Lockfile>,
    tarballs: Mutex<HashMap<String, Arc<Vec<u8>>>>,
}

impl<'a> Resolver<'a> {
    pub fn new(
        oci: &'a oci::Client,
        config_path: Option<&'a str>,
        workspace_root: &'a str,
    ) -> Self {
        Resolver {
            oci,
            config_path,
            workspace_root,
            lockfile: None,
            tarballs: Mutex::default(),
        }
    }

    pub fn log(&self) -> &'a Log {
        &self.oci.session.log
    }

    fn trace(&self, text: &str) {
        self.log().write(text, Level::Trace);
    }

    fn integrity(&self, id: &str) -> Result<Option<&str>> {
        self.lockfile.as_ref().map_or(Ok(None), |l| l.integrity(id))
    }

    /// Finds a Feature. The ID is updated if it is outdated. `None` if it can't be used, after
    /// logging the reason.
    pub fn process(&self, id: &mut String, options: &Value) -> Result<Option<FeatureSet>> {
        let log = self.log();
        log.debug(&format!("* Processing feature: {id}"));
        let user_id = id.clone();
        *id = updated_id(id, Some(log));

        if !id.contains(['/', '\\']) {
            let message = format!(
                "Legacy feature '{id}' not supported. Please check https://containers.dev/features for replacements.
If you were hoping to use local Features, remember to prepend your Feature name with \"./\". Please check https://containers.dev/implementors/features-distribution/#addendum-locally-referenced for more information."
            );
            log.error(&message);
            return Err(Error::described(message));
        }
        let named = |name: &str| json!({ "id": name, "name": id.as_str(), "value": options, "included": true });
        if id.starts_with("https://") {
            log.debug("Remote tar file found.");
            let source = self.tarball_source(id)?;
            return Ok(source.map(|(name, uri)| {
                FeatureSet::new(Source::Tarball { uri }, &user_id, named(&name))
            }));
        }
        if is_local(id) {
            log.debug("Local disk feature.");
            let path = self.local_path(id);
            return Ok(path.map(|path| {
                let feature = named(paths::basename(id));
                FeatureSet::new(Source::File { path }, &user_id, feature)
            }));
        }

        if let Some(reference) = Reference::parse(id, Some(log))? {
            if let Some(manifest) = self.oci.manifest(&reference, self.integrity(id)?)? {
                let feature = json!({ "id": reference.id, "included": true, "value": options });
                let source = Source::Oci {
                    reference,
                    manifest,
                };
                return Ok(Some(FeatureSet::new(source, &user_id, feature)));
            }
        }
        log.write(&format!("Could not resolve Feature manifest for '{id}'.  If necessary, provide registry credentials with 'docker login <registry>'."), Level::Warning);
        self.trace("Falling back to legacy GitHub Releases mode to acquire Feature.");
        log.debug("Github feature.");
        let parts: Vec<_> = id.split('@').collect();
        if parts.len() > 2 {
            log.error("Parse error. Use the '@' symbol only to designate a version tag.");
            return Ok(None);
        }
        let tag = parts.get(1).filter(|t| **t != "latest");
        let path: Vec<_> = parts[0].split('/').collect();
        let (&[owner, repo, name], true) = (&path[..], path.iter().all(|p| !p.is_empty())) else {
            return Ok(self.not_resolved(id));
        };
        if !is_feature_name(name) {
            return Ok(self.not_resolved(id));
        }
        let source = Source::GitHub {
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            tag: tag.map(|t| t.to_string()),
        };
        Ok(Some(FeatureSet::new(source, &user_id, named(name))))
    }

    fn not_resolved(&self, id: &str) -> Option<FeatureSet> {
        self.log().error(&format!("Could not resolve Feature '{id}'.  Ensure the Feature is published and accessible from your current environment."));
        None
    }

    /// The name of the Feature and the URL.
    fn tarball_source(&self, id: &str) -> Result<Option<(String, String)>> {
        let url = parse_url(id)?;
        let file = url.path().rsplit('/').next().unwrap_or("");
        let regex = Regex::new("devcontainer-feature-(.*).tgz").unwrap();
        let Some(name) = regex.captures(file).map(|c| c[1].to_owned()) else {
            self.log().error(&format!("Expected tarball name to follow 'devcontainer-feature-<feature-id>.tgz' format.  Received '{file}'"));
            return Ok(None);
        };
        if name.is_empty() || !is_feature_name(&name) {
            self.log().error(&format!("Parse error. Specify a feature id with alphanumeric, dash, or underscore characters. Received {name}."));
            return Ok(None);
        }
        Ok(Some((name, url.to_string())))
    }

    /// Only Features in the `.devcontainer` folder are allowed.
    fn local_path(&self, id: &str) -> Option<String> {
        let error = |text: &str| {
            self.log().error(text);
            None
        };
        if id.starts_with('/') {
            return error("An Absolute path to a local feature is not allowed.");
        }
        let Some(config_path) = self.config_path else {
            return error("A local feature requires a configuration path.");
        };
        let path = paths::resolve(paths::dirname(config_path), id);
        let parent = paths::resolve(self.workspace_root, ".devcontainer");
        if paths::relative(&parent, &path).contains("..") {
            return error(&format!("Local file path parse error. Resolved path must be a child of the .devcontainer/ folder.  Parsed: {path}"));
        }
        self.trace(&format!("Resolved: {id}  ->  {path}"));
        Some(path)
    }

    /// The content of devcontainer-feature.json, if it can be found before the installation.
    pub fn metadata(&self, set: &FeatureSet) -> Result<Option<Obj>> {
        let content = match &set.source {
            Source::Oci {
                reference,
                manifest,
            } => return self.oci.metadata(reference, manifest),
            Source::File { path } => {
                let file = format!("{path}/{FEATURE_FILE}");
                Some(std::fs::read(&file).map_err(|e| Error::open(&e, &file))?)
            }
            Source::Tarball { uri } => {
                let headers = self.headers(uri);
                let tarball = self.fetch_tarball(uri, self.integrity(uri)?, headers);
                let content = tarball.map(|t| archive::read(&t, FEATURE_FILE));
                content.and_then(Result::ok).flatten()
            }
            Source::GitHub { .. } => None,
        };
        Ok(content.and_then(|c| parse_object(&c)))
    }

    /// With GitHub's authentication.
    fn headers(&self, uri: &str) -> Vec<(&'static str, String)> {
        if !is_github(uri) {
            return Vec::new();
        }
        let Some(token) = &self.oci.session.env.github_token else {
            let text = "No environment GITHUB_TOKEN available.";
            self.log().debug(text);
            return Vec::new();
        };
        self.log().debug("Using environment GITHUB_TOKEN.");
        vec![("authorization", format!("Bearer {token}"))]
    }

    fn fetch(&self, uri: &str, headers: Vec<(&'static str, String)>) -> Result<Vec<u8>> {
        let mut request = Request::get(parse_url(uri)?);
        request.headers.extend(headers);
        self.oci.session.client.fetch(&request, self.log())
    }

    /// `None` if it can't be downloaded or has another digest.
    fn fetch_tarball(
        &self,
        uri: &str,
        digest: Option<&str>,
        headers: Vec<(&'static str, String)>,
    ) -> Option<Arc<Vec<u8>>> {
        let known = self.tarballs.lock().unwrap().get(uri).cloned();
        let result = known.map_or_else(
            || {
                let shown = display_url(uri);
                self.log().debug(&format!("Fetching tarball at {shown}"));
                let content = Arc::new(self.fetch(uri, headers)?);
                let mut tarballs = self.tarballs.lock().unwrap();
                tarballs.insert(uri.to_owned(), content.clone());
                Ok(content)
            },
            Ok,
        );
        let result = result.and_then(|content: Arc<Vec<u8>>| match digest {
            Some(digest) if sha256(&content) != digest => Err(Error::new(format!(
                "Digest did not match for {}.",
                display_url(uri)
            ))),
            _ => Ok(content),
        });
        match result {
            Ok(content) => (!content.is_empty()).then_some(content),
            Err(e) => {
                let text = format!(
                    "Caught failure when fetching from URI '{}': Error: {e}",
                    display_url(uri)
                );
                self.trace(&text);
                None
            }
        }
    }

    /// Requests manifests ahead of time, as every request takes a while. They are remembered by
    /// the client, and problems are handled when they are needed.
    fn prefetch(&self, features: &[UserFeature]) {
        fn start<'s>(
            resolver: &'s Resolver,
            scope: &'s std::thread::Scope<'s, '_>,
            seen: &'s Mutex<HashSet<String>>,
            id: String,
        ) {
            if is_local(&id)
                || !id.contains('/')
                || id.starts_with("https://")
                || !seen.lock().unwrap().insert(id.clone())
            {
                return;
            }
            scope.spawn(move || {
                let reference = Reference::parse(&id, None).ok().flatten()?;
                let integrity = resolver.integrity(&id).ok()?;
                let manifest = resolver.oci.manifest(&reference, integrity).ok()??;
                let metadata = manifest.metadata()??;
                let depends_on = metadata.get("dependsOn").and_then(Value::as_object);
                let depends_on = depends_on.into_iter().flatten().map(|d| d.0.as_str());
                let after = metadata.get("installsAfter").and_then(Value::as_array);
                let after = after.into_iter().flatten().filter_map(Value::as_str);
                for id in depends_on.chain(after) {
                    start(resolver, scope, seen, updated_id(id, None));
                }
                Some(())
            });
        }
        let seen = Mutex::default();
        std::thread::scope(|scope| {
            for feature in features {
                start(self, scope, &seen, updated_id(&feature.id, None));
            }
        });
    }

    /// Finds the Features and everything they depend on.
    pub fn graph(&self, features: &[UserFeature], override_order: Option<&Value>) -> Result<Graph> {
        self.prefetch(features);
        Graph::build(self, features, override_order)
    }

    /// Downloads a Feature and reads its metadata.
    fn install(&self, set: &mut FeatureSet, index: usize, folder: &str) -> Result<()> {
        let log = self.log();
        check_id(set.id(), &set.user_id)?;
        let consecutive_id = format!("{}_{index}", set.id());
        let path = format!("{folder}/{consecutive_id}");
        set.feature.insert("cachePath".into(), path.clone().into());
        set.feature
            .insert("consecutiveId".into(), consecutive_id.clone().into());
        let kind = match &set.source {
            Source::Oci { .. } => "oci",
            Source::Tarball { .. } => "direct-tarball",
            Source::File { .. } => "file-path",
            Source::GitHub { .. } => "github-repo",
        };
        let name = format!("{consecutive_id}_{kind}");
        log.debug(&format!("* Fetching feature: {name}"));
        let parsed = |valid: bool| {
            valid.then_some(()).ok_or_else(|| Error::new(format!("Failed to parse feature '{name}'. Please check your devcontainer.json 'features' attribute.")))
        };
        std::fs::create_dir_all(&path)?;
        let mut uris = match set.source.clone() {
            Source::Oci {
                reference,
                manifest,
            } => {
                self.oci.extract(&reference, &manifest, Path::new(&path))?;
                parsed(self.apply_metadata(set, &path, Some(&manifest.digest))?)?;
                let version = set.version().unwrap_or("undefined");
                log.debug(&format!("* Fetched feature: {name} version {version}"));
                return Ok(());
            }
            Source::File { path: source } => {
                copy_folder(Path::new(&source), Path::new(&path))?;
                return parsed(self.apply_metadata(set, &path, None)?);
            }
            Source::Tarball { uri } => {
                let integrity = self.integrity(&uri)?;
                vec![(uri, integrity)]
            }
            Source::GitHub { owner, repo, tag } => {
                let uri = github_uri(&owner, &repo, tag.as_deref());
                let (id, v1) = (set.id(), V1_ASSET_NAME);
                vec![
                    (format!("{uri}/{id}.tgz"), None),
                    (format!("{uri}/{v1}"), None),
                ]
            }
        };
        let mut headers = self.headers(&uris[0].0);
        if let (Source::GitHub { owner, repo, tag }, false) = (&set.source, headers.is_empty()) {
            let text = "GITHUB_TOKEN available. Attempting to fetch via GH API.";
            log.write(text, Level::Info);
            let api = github_api_uri(owner, repo, tag.as_deref());
            match self.github_asset(&api, set.id(), &headers)? {
                Some(uri) => uris.insert(0, (uri, None)),
                None => log.write("Failed to generate autenticated tarball URI for provided feature, despite a GitHub token present", Level::Warning),
            }
            headers.push(("accept", "Accept: application/octet-stream".into()));
        }
        for (uri, digest) in &uris {
            let Some(tarball) = self.fetch_tarball(uri, *digest, headers.clone()) else {
                continue;
            };
            let filter = |file: &str| {
                !file.starts_with("./.") && file.strip_prefix("./") != Some(V1_ASSET_NAME)
            };
            if let Err(e) = archive::extract(&tarball, Path::new(&path), filter) {
                self.trace(&format!(
                    "Caught failure when fetching from URI '{}': {e}",
                    display_url(uri)
                ));
                continue;
            }
            return parsed(self.apply_metadata(set, &path, Some(&sha256(&tarball)))?);
        }
        let count = uris.len();
        Err(Error::new(format!(
            "(!) Failed to fetch tarball for {name} after attempting {count} possibilities."
        )))
    }

    /// The URL of a release's file from GitHub's API.
    fn github_asset(
        &self,
        api_uri: &str,
        id: &str,
        headers: &[(&'static str, String)],
    ) -> Result<Option<String>> {
        let release = self.fetch(api_uri, headers.to_vec())?;
        let release: Value =
            serde_json::from_slice(&release).map_err(|e| Error::new(e.to_string()))?;
        let assets = release.get("assets").and_then(Value::as_array);
        let find = |name: &str| {
            let mut assets = assets.into_iter().flatten();
            let asset = assets.find(|a| a.get("name").is_some_and(|n| n == name))?;
            asset.get("url")?.as_str().map(str::to_owned)
        };
        let url = find(&format!("{id}.tgz")).or_else(|| find(V1_ASSET_NAME));
        if url.is_none() {
            let text = "Unable to fetch release artifact URI from GitHub API";
            self.log().error(text);
        }
        Ok(url)
    }

    /// Adds the metadata of the downloaded Feature. Returns whether there was any.
    fn apply_metadata(
        &self,
        set: &mut FeatureSet,
        folder: &str,
        digest: Option<&str>,
    ) -> Result<bool> {
        let read = |file: &str| std::fs::read(Path::new(folder).join(file)).ok();
        let metadata = if let Some(content) = read(FEATURE_FILE) {
            set.internal_version = Some("2");
            set.computed_digest = digest.map(str::to_owned);
            parse_object(&content).unwrap_or_default()
        } else if let Some(content) = read(V1_FEATURES_FILE) {
            set.internal_version = Some("1");
            let features = parse_object(&content).and_then(|mut c| c.remove("features"));
            let mut features = match features {
                Some(Value::Array(features)) => features.into_iter(),
                _ => Vec::new().into_iter(),
            };
            let id = set.id();
            match features.find(|f| f.get("id").is_some_and(|i| i == id)) {
                Some(Value::Object(feature)) => feature,
                _ => {
                    self.log().error(&format!(
                        "Failed to find feature '{id}' in provided v1 metadata file"
                    ));
                    return Ok(false);
                }
            }
        } else {
            self.log().error(&format!(
                "Failed to find {V1_FEATURES_FILE} metadata file (v1)"
            ));
            return Ok(false);
        };
        let mut feature = metadata;
        feature.extend(std::mem::take(&mut set.feature));
        check_lines(&feature, &set.user_id)?;
        set.feature = update_from_old_properties(feature);
        Ok(true)
    }
}

/// Whether the token for GitHub can be sent there.
fn is_github(uri: &str) -> bool {
    parse_url(uri).is_ok_and(|url| {
        url.scheme() == "https"
            && matches!(url.host_str(), Some("github.com" | "api.github.com"))
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// The ID in the metadata of a Feature becomes the name of a folder and a part of the Dockerfile.
fn check_id(id: &str, user_id: &str) -> Result<()> {
    let is_valid = |c: char| c.is_alphanumeric() || "._-".contains(c);
    if !id.is_empty() && !id.starts_with('.') && id.chars().all(is_valid) {
        return Ok(());
    }
    Err(Error::new(format!(
        "The Feature '{user_id}' has an invalid ID in its {FEATURE_FILE}: {id:?}"
    )))
}

/// Line breaks would add instructions to the Dockerfile or entries to the Compose file.
fn check_lines(feature: &Obj, user_id: &str) -> Result<()> {
    fn has_line_break(value: &Value) -> bool {
        let is_break = |c| c == '\n' || c == '\r';
        match value {
            Value::String(s) => s.contains(is_break),
            Value::Array(a) => a.iter().any(has_line_break),
            Value::Object(o) => o
                .iter()
                .any(|(k, v)| k.contains(is_break) || has_line_break(v)),
            _ => false,
        }
    }
    for key in ["containerEnv", "capAdd", "securityOpt", "mounts"] {
        if feature.get(key).is_some_and(has_line_break) {
            return Err(Error::new(format!(
                "The Feature '{user_id}' has a line break in '{key}', which is not supported."
            )));
        }
    }
    Ok(())
}

fn parse_object(content: &[u8]) -> Option<Obj> {
    match jsonc::parse(&String::from_utf8_lossy(content)) {
        Some(Value::Object(o)) => Some(o),
        _ => None,
    }
}

/// Moves `extensions` and `settings` to `customizations.vscode`.
fn update_from_old_properties(mut feature: Obj) -> Obj {
    let mut take = |key: &str| match get_truthy(&feature, key) {
        Some(_) => feature.shift_remove(key),
        None => None,
    };
    let (extensions, settings) = (take("extensions"), take("settings"));
    if extensions.is_none() && settings.is_none() {
        return feature;
    }
    let object = |o: Option<&Value>| o.and_then(Value::as_object).cloned().unwrap_or_default();
    let mut customizations = object(feature.get("customizations"));
    let mut vscode = object(customizations.get("vscode"));
    if let Some(extensions) = extensions {
        let mut all = match vscode.get("extensions") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        match extensions {
            Value::Array(a) => all.extend(a),
            other => all.push(other),
        }
        vscode.insert("extensions".into(), all.into());
    }
    if let Some(settings) = settings {
        let mut all = object(Some(&settings));
        all.extend(object(vscode.get("settings")));
        vscode.insert("settings".into(), all.into());
    }
    customizations.insert("vscode".into(), vscode.into());
    feature.insert("customizations".into(), customizations.into());
    feature
}

pub fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (kind, source, target) = (entry.file_type()?, entry.path(), to.join(entry.file_name()));
        if kind.is_dir() {
            copy_folder(&source, &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

/// Where a run keeps its Features.
fn create_features_folder() -> Result<String> {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    let time = time.map_or(0, |t| t.as_millis());
    let cache = paths::create_cache_folder()?;
    let folder = format!("{cache}/container-features/{UPSTREAM_VERSION}-{time}");
    std::fs::create_dir_all(&folder)?;
    Ok(folder)
}

/// Finds and downloads all Features. Returns `None` without any.
pub fn resolve(
    oci: &oci::Client,
    config: &Obj,
    config_path: Option<&str>,
    workspace_root: &str,
    additional: &Obj,
    lockfile_mode: lockfile::Mode,
) -> Result<Option<FeaturesConfig>> {
    let Some(features) = user_features(config, additional) else {
        return Ok(None);
    };
    let mut resolver = Resolver::new(oci, config_path, workspace_root);
    let log = resolver.log();
    let features = update_merged_features(features, log);
    if let (Some(path), true) = (config_path, lockfile_mode != lockfile::Mode::Ignore) {
        resolver.lockfile = Lockfile::read(path)?;
    }
    let folder = create_features_folder()?;
    let mut graph = resolver.graph(&features, config.get("overrideFeatureInstallOrder"))?;
    let sets = installation_order(&mut graph, log)?;
    let mut sets =
        sets.ok_or_else(|| Error::new("Failed to compute Feature installation order!"))?;
    std::thread::scope(|scope| {
        // Problems are handled below.
        for set in &sets {
            if let Source::Oci {
                reference,
                manifest,
            } = &set.source
            {
                scope.spawn(|| oci.layer(reference, manifest).is_ok());
            }
        }
    });
    for (index, set) in sets.iter_mut().enumerate() {
        resolver.install(set, index, &folder).map_err(|e| {
            log.error(&format!("(!) ERR: Failed to fetch feature: {e} "));
            e
        })?;
    }
    log_advisories(&sets, &oci.session.client, log)?;
    if let (Some(path), true) = (config_path, lockfile_mode != lockfile::Mode::Ignore) {
        let configured = config.get("features").and_then(Value::as_object);
        let is_additional = |id: &str| {
            additional.contains_key(id) && !configured.is_some_and(|c| c.contains_key(id))
        };
        let content = lockfile::generate(&sets, is_additional);
        lockfile::write(path, &content, lockfile_mode == lockfile::Mode::Frozen)?;
    }
    let config = FeaturesConfig { sets, folder };
    log.write(&stringify_pretty(&config.to_json(), 2), Level::Trace);
    Ok(Some(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_the_token_only_to_github() {
        for uri in [
            "https://github.com/a/b.tgz",
            "https://api.github.com/repos/a",
        ] {
            assert!(is_github(uri), "{uri}");
        }
        for uri in [
            "https://github.com.evil.example/a",
            "https://github.com@evil.example/a",
            "https://x@github.com/a",
            "https://github.com:444/a",
            "http://github.com/a",
            "https://github.community/a",
        ] {
            assert!(!is_github(uri), "{uri}");
        }
    }

    #[test]
    fn refuses_metadata_with_other_meanings() {
        for id in ["a", "go-1.2_x", "Übung"] {
            assert!(check_id(id, "f").is_ok(), "{id}");
        }
        for id in ["", "..", "../../x", "a/b", "a b", "a\nRUN x", "a;b", "$x"] {
            assert!(check_id(id, "f").is_err(), "{id}");
        }
        let check = |feature: Value| check_lines(feature.as_object().unwrap(), "f");
        assert!(check(json!({"containerEnv": {"A": "b"}, "mounts": ["x"]})).is_ok());
        assert!(check(json!({"containerEnv": {"A": "b\nRUN x"}})).is_err());
        assert!(check(json!({"containerEnv": {"A\n": "b"}})).is_err());
        assert!(check(json!({"mounts": [{"source": "a\nb"}]})).is_err());
    }
}
