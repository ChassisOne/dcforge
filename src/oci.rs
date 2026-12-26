//! Features in OCI registries, ported from upstream's `containerCollectionsOCI.ts`.
//! See https://github.com/opencontainers/distribution-spec/blob/v1.0.1/spec.md.

use crate::archive;
use crate::error::{Error, Result};
use crate::http::{parse_url, Request, Response};
use crate::js::{stringify, stringify_pretty, Obj};
use crate::jsonc;
use crate::log::{Level, Log};
use crate::oci_auth::{Session, Target};
use crate::semver::Version;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const DEVCONTAINER_MEDIA_TYPE: &str = "application/vnd.devcontainers";
const PATH_REGEX: &str = r"^[a-z0-9]+([._-][a-z0-9]+)*(/[a-z0-9]+([._-][a-z0-9]+)*)*$";
/// As it is written in messages.
const PATH_REGEX_JS: &str = r"/^[a-z0-9]+([._-][a-z0-9]+)*(\/[a-z0-9]+([._-][a-z0-9]+)*)*$/";
const VERSION_REGEX: &str = r"^[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}$";

pub fn sha256(content: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(content))
}

/// A parsed identifier like `ghcr.io/devcontainers/features/go:1.0.0`.
#[derive(Clone, Debug, PartialEq)]
pub struct Reference {
    pub scheme: &'static str,
    pub id: String,
    owner: String,
    pub namespace: String,
    pub registry: String,
    /// The registry and path.
    pub resource: String,
    pub path: String,
    /// The digest or otherwise the tag.
    version: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

fn is_match(regex: &'static OnceLock<Regex>, pattern: &str, text: &str) -> bool {
    regex
        .get_or_init(|| Regex::new(pattern).unwrap())
        .is_match(text)
}

fn is_version(text: &str) -> bool {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    is_match(&REGEX, VERSION_REGEX, text)
}

fn is_path(text: &str) -> bool {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    is_match(&REGEX, PATH_REGEX, text)
}

impl Reference {
    /// Returns `None` after logging the reason if the identifier isn't valid.
    pub fn parse(input: &str, log: Option<&Log>) -> Result<Option<Self>> {
        let write = |text: &str, level| {
            if let Some(log) = log {
                log.write(text, level);
            }
        };
        let error = |text: String| {
            write(&text, Level::Error);
            Ok(None)
        };
        let input = input.to_lowercase();
        if input.starts_with('.') {
            return error(format!(
                "Input '{input}' failed validation.  Expected input to not start with '.'"
            ));
        }
        // The colon could also be before a port.
        let split_tag = |s: &str| match s.rfind(':') {
            Some(i) if s.rfind('/').map_or(true, |slash| i > slash) => {
                (s[..i].to_owned(), Some(s[i + 1..].to_owned()))
            }
            _ => (s.to_owned(), None),
        };
        let (mut resource, mut tag) = split_tag(&input);
        let mut digest = None;
        if let Some((name, input_digest)) = input.rsplit_once('@') {
            (resource, tag) = split_tag(name);
            let parts: Vec<_> = input_digest.split(':').collect();
            let [algorithm, hash] = parts[..] else {
                return error(format!("Failed to parse digest '{input_digest}'.   Expected format: 'sha256:abcdefghijk'"));
            };
            if algorithm != "sha256" {
                return error(format!("Digest algorithm for input '{input}' failed validation.  Expected hashing algorithm to be 'sha256'."));
            }
            if !is_version(hash) {
                // This is not fatal.
                write(&format!("Digest for input '{input}' failed validation.  Expected digest to match regex '/{VERSION_REGEX}/'."), Level::Error);
            }
            digest = Some(input_digest.to_owned());
        } else if tag.is_none() {
            tag = Some("latest".into());
        }
        if let Some(tag) = tag.as_ref().filter(|t| !t.is_empty() && !is_version(t)) {
            return error(format!("Tag '{tag}' for input '{input}' failed validation.  Expected digest to match regex '/{VERSION_REGEX}/'."));
        }

        let mut parts: Vec<_> = resource.split('/').collect();
        if parts.get(1) == Some(&"devcontainers-contrib") {
            write(
                "Redirecting 'devcontainers-contrib' to 'devcontainers-extra'.",
                Level::Debug,
            );
            parts[1] = "devcontainers-extra";
        }
        let id = parts[parts.len() - 1].to_owned();
        let namespace = parts.get(1..parts.len() - 1).unwrap_or(&[]).join("/");
        let path = format!("{namespace}/{id}");
        if !is_path(&path) {
            return error(format!("Path '{path}' for input '{input}' failed validation.  Expected path to match regex '{PATH_REGEX_JS}'."));
        }
        let (registry, owner) = (parts[0].to_owned(), parts[1].to_owned());
        let non_empty = tag.clone().filter(|t| !t.is_empty());
        let version = digest.clone().or(non_empty);
        Ok(Some(Reference {
            scheme: scheme(&registry)?,
            id,
            owner,
            namespace,
            registry,
            resource,
            path,
            version: version.unwrap_or_else(|| "latest".into()),
            tag,
            digest,
        }))
    }

    /// Where the metadata of all Features or Templates of a namespace is.
    pub fn collection(registry: &str, namespace: &str) -> Result<Option<Self>> {
        let (registry, path) = (registry.to_lowercase(), namespace.to_lowercase());
        if !is_path(&path) {
            return Ok(None);
        }
        Ok(Some(Reference {
            scheme: scheme(&registry)?,
            id: String::new(),
            owner: path.split('/').next().unwrap_or("").to_owned(),
            namespace: path.clone(),
            resource: format!("{registry}/{path}"),
            registry,
            path,
            version: "latest".into(),
            tag: Some("latest".into()),
            digest: None,
        }))
    }

    pub fn to_json(&self) -> Value {
        let mut result = json!({
            "scheme": self.scheme,
            "id": self.id,
            "owner": self.owner,
            "namespace": self.namespace,
            "registry": self.registry,
            "resource": self.resource,
            "path": self.path,
            "version": self.version,
        });
        let object = result.as_object_mut().unwrap();
        for (name, value) in [("tag", &self.tag), ("digest", &self.digest)] {
            if let Some(value) = value {
                object.insert(name.into(), value.clone().into());
            }
        }
        result
    }

    fn target(&self) -> Target<'_> {
        Target {
            scheme: self.scheme,
            registry: &self.registry,
        }
    }

    fn url(&self, rest: &str) -> String {
        format!(
            "{}://{}/v2/{}/{rest}",
            self.scheme, self.registry, self.path
        )
    }
}

/// Whether the expected version is a digest, but not that of the content.
fn is_other_digest(expected: &str, content: &[u8]) -> bool {
    expected.starts_with("sha256:") && expected != sha256(content)
}

fn scheme(registry: &str) -> Result<&'static str> {
    let url = parse_url(&format!("https://{registry}"))?;
    let is_local = url.host_str() == Some("localhost");
    Ok(if is_local { "http" } else { "https" })
}

#[derive(Debug)]
pub struct Manifest {
    pub json: Value,
    pub digest: String,
    /// The resource with the digest.
    pub canonical_id: String,
}

impl Manifest {
    pub fn layer_digest(&self) -> Result<&str> {
        let digest = self
            .json
            .pointer("/layers/0/digest")
            .and_then(Value::as_str);
        digest.ok_or_else(|| Error::new("Manifest without layers."))
    }

    /// The content of `devcontainer-feature.json`, which newer manifests contain.
    pub fn metadata(&self) -> Option<Option<Value>> {
        let annotations = self.json.get("annotations")?;
        let metadata = annotations.get("dev.containers.metadata")?.as_str()?;
        (!metadata.is_empty()).then(|| jsonc::parse(metadata))
    }
}

/// Like `linux/arm64/v8`.
#[derive(Clone, Debug)]
pub struct Platform {
    pub os: String,
    pub arch: String,
    pub variant: Option<String>,
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.arch)?;
        self.variant.iter().try_for_each(|v| write!(f, "/{v}"))
    }
}

/// Adds Docker's default registry and namespace.
fn qualify_image_name(name: &str) -> String {
    match name.split('/').collect::<Vec<_>>()[..] {
        [_] => format!("docker.io/library/{name}"),
        ["docker.io", image] => format!("docker.io/library/{image}"),
        [_, _] => format!("docker.io/{name}"),
        _ => name.to_owned(),
    }
}

/// What an artifact consists of.
pub struct Layer<'a> {
    pub media_type: &'a str,
    /// The name of the file.
    pub title: &'a str,
    pub content: &'a [u8],
}

/// The content of the configuration of all artifacts.
const EMPTY_CONFIG: &[u8] = b"{}";

fn manifest_json(layer: &Layer, annotations: Option<Obj>) -> Value {
    let descriptor = |media_type: &str, content: &[u8]| {
        json!({
            "mediaType": media_type,
            "digest": sha256(content),
            "size": content.len(),
        })
    };
    let mut data = descriptor(layer.media_type, layer.content);
    data["annotations"] = json!({ "org.opencontainers.image.title": layer.title });
    let mut manifest = json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "config": descriptor(DEVCONTAINER_MEDIA_TYPE, EMPTY_CONFIG),
        "layers": [data],
    });
    if let Some(annotations) = annotations {
        manifest["annotations"] = annotations.into();
    }
    manifest
}

fn push_error(action: &str, what: &str, response: &Response) -> Error {
    let (status, text) = (response.status, response.text());
    Error::new(format!(
        "Failed to {action} '{what}': {status} {}",
        text.trim_end()
    ))
}

type Memo<T> = Mutex<HashMap<String, Arc<OnceLock<T>>>>;

/// Remembers the result, making others that need the same one wait.
fn memoize<T: Clone>(memo: &Memo<T>, key: String, get: impl FnOnce() -> T) -> T {
    let entry = memo.lock().unwrap().entry(key).or_default().clone();
    entry.get_or_init(get).clone()
}

/// Reads from registries, everything at most once.
pub struct Client {
    pub session: Session,
    /// What is looked up, for the diagnostics.
    pub kind: &'static str,
    manifests: Memo<Result<Option<Arc<Manifest>>>>,
    blobs: Memo<Option<Arc<Vec<u8>>>>,
}

impl Client {
    pub fn new(session: Session) -> Self {
        Client {
            session,
            kind: "feature",
            manifests: Memo::default(),
            blobs: Memo::default(),
        }
    }

    fn log(&self) -> &Log {
        &self.session.log
    }

    /// The details of an image like those of `docker image inspect`, without downloading it.
    pub fn image_details(&self, name: &str, platform: &Platform) -> Result<Value> {
        let name = qualify_image_name(name);
        let reference = Reference::parse(&name, Some(self.log()))?
            .ok_or_else(|| Error::new(format!("Could not parse image name '{name}'")))?;
        let server = match reference.registry.as_str() {
            "docker.io" => "registry-1.docker.io",
            registry => registry,
        };
        let get = |rest: String, accept: &str| -> Result<Option<Vec<u8>>> {
            let (scheme, path) = (reference.scheme, &reference.path);
            let url = format!("{scheme}://{server}/v2/{path}/{rest}");
            self.log().write(&format!("Fetching {url}"), Level::Trace);
            let request = Request::get(parse_url(&url)?).header("accept", accept);
            let response = self.session.request(request, reference.target(), "image")?;
            Ok(response.filter(|r| r.is_success()).map(|r| r.body))
        };
        let get_manifest = |version: &str, media_type| -> Result<Option<Value>> {
            let body = get(format!("manifests/{version}"), media_type)?;
            if body.as_ref().is_some_and(|b| is_other_digest(version, b)) {
                return Err(Error::new(format!("Digest did not match for {name}.")));
            }
            Ok(body.and_then(|b| serde_json::from_slice(&b).ok()))
        };
        let config_digest = |manifest: Option<Value>| {
            let digest = manifest?.pointer("/config/digest")?.as_str()?.to_owned();
            Some(digest)
        };
        let docker_type = "application/vnd.docker.distribution.manifest.v2+json";
        // Some registries return an index for this type too.
        let mut digest = config_digest(get_manifest(&reference.version, docker_type)?);
        if digest.is_none() {
            let index_type = "application/vnd.oci.image.index.v1+json";
            let index = get_manifest(&reference.version, index_type)?;
            let manifests = index.as_ref().and_then(|i| i.get("manifests")?.as_array());
            let is_wanted = |m: &&Value| {
                let is = |key: &str, value: &str| m["platform"][key] == value;
                let variant = platform.variant.as_deref().filter(|v| !v.is_empty());
                is("architecture", &platform.arch)
                    && is("os", &platform.os)
                    && variant.map_or(true, |v| is("variant", v))
            };
            let manifest = manifests.and_then(|m| m.iter().find(is_wanted));
            if let Some(manifest) = manifest.and_then(|m| m["digest"].as_str()) {
                digest = config_digest(get_manifest(manifest, MANIFEST_MEDIA_TYPE)?);
            }
        }
        let digest = digest.ok_or_else(|| Error::new(format!("No manifest found for {name}.")))?;
        let fail = || Error::new(format!("Failed to fetch blob for {name}."));
        let blob = get(format!("blobs/{digest}"), "*/*")?.ok_or_else(fail)?;
        if is_other_digest(&digest, &blob) {
            return Err(Error::new(format!("Digest did not match for {name}.")));
        }
        let blob: Value = serde_json::from_slice(&blob).map_err(|_| fail())?;
        let mut details = json!({
            "Id": digest,
            "Config": blob.get("config").cloned().unwrap_or_else(|| json!({})),
            "Os": platform.os,
            "Architecture": platform.arch,
        });
        if let Some(variant) = &platform.variant {
            details["Variant"] = variant.clone().into();
        }
        Ok(details)
    }

    fn get(&self, reference: &Reference, url: &str, accept: &str) -> Result<Option<Response>> {
        let request = Request::get(parse_url(url)?).header("accept", accept);
        self.session.request(request, reference.target(), self.kind)
    }

    /// The manifest for the digest, or the reference's version, if it exists.
    pub fn manifest(
        &self,
        reference: &Reference,
        digest: Option<&str>,
    ) -> Result<Option<Arc<Manifest>>> {
        let registry = &reference.registry;
        if !registry.contains('.') && !registry.starts_with("localhost") {
            return Ok(None);
        }
        let digest = digest.filter(|d| !d.is_empty());
        let version = digest.unwrap_or(&reference.version);
        let url = reference.url(&format!("manifests/{version}"));
        memoize(&self.manifests, url.clone(), || {
            let digest = digest.or(reference.digest.as_deref());
            let manifest = self.fetch_manifest(reference, &url, digest)?;
            Ok(manifest.map(Arc::new))
        })
    }

    fn fetch_manifest(
        &self,
        reference: &Reference,
        url: &str,
        expected_digest: Option<&str>,
    ) -> Result<Option<Manifest>> {
        self.log()
            .write(&format!("manifest url: {url}"), Level::Trace);
        let Some(response) = self.get(reference, url, MANIFEST_MEDIA_TYPE)? else {
            self.log().error(&format!("Request '{url}' failed"));
            return Ok(None);
        };
        if response.status > 299 {
            // Expected if it does not exist.
            let text = format!(
                "Did not fetch target with expected mimetype '{MANIFEST_MEDIA_TYPE}': {}",
                response.text()
            );
            self.log().write(&text, Level::Trace);
            return Ok(None);
        }
        let digest = sha256(&response.body);
        let sent_digest = response.header("docker-content-digest");
        let sent_digest = sent_digest.filter(|d| d.starts_with("sha256:"));
        let mut expected = expected_digest.into_iter().chain(sent_digest.as_deref());
        if expected.any(|e| e != digest) {
            let resource = &reference.resource;
            return Err(Error::new(format!("Digest did not match for {resource}.")));
        }
        let json: Value =
            serde_json::from_slice(&response.body).map_err(|e| Error::new(e.to_string()))?;
        if json.is_null() {
            return Ok(None);
        }
        let media_type = json.pointer("/config/mediaType").and_then(Value::as_str);
        if media_type != Some(DEVCONTAINER_MEDIA_TYPE) {
            let media_type = media_type.unwrap_or("undefined");
            self.log()
                .error(&format!("(!) Unexpected manifest media type: {media_type}"));
            return Ok(None);
        }
        Ok(Some(Manifest {
            json,
            canonical_id: format!("{}@{digest}", reference.resource),
            digest,
        }))
    }

    /// Uploads an artifact and gives it the tags. Returns its digest.
    /// See https://github.com/opencontainers/distribution-spec/blob/v1.0.1/spec.md#push.
    pub fn push(
        &self,
        reference: &Reference,
        layer: &Layer,
        annotations: Option<Obj>,
        tags: &[String],
    ) -> Result<String> {
        let manifest = manifest_json(layer, annotations);
        self.log().write(
            &format!("Generated manifest: \n{}", stringify_pretty(&manifest, 4)),
            Level::Trace,
        );
        let manifest = stringify(&manifest).into_bytes();
        let digest = sha256(&manifest);
        if self.manifest(reference, Some(&digest))?.is_none() {
            self.push_blob(reference, EMPTY_CONFIG)?;
            self.push_blob(reference, layer.content)?;
        }
        for tag in tags {
            let url = reference.url(&format!("manifests/{tag}"));
            let send = || {
                let request = Request::new("PUT", parse_url(&url)?, manifest.clone())
                    .header("content-type", MANIFEST_MEDIA_TYPE);
                self.send(reference, request)
            };
            let mut response = send()?;
            if response.status == 429 {
                let text = format!(
                    "Failed to PUT manifest for tag {tag} due to too many requests. Retrying..."
                );
                self.log().write(&text, Level::Warning);
                std::thread::sleep(std::time::Duration::from_secs(2));
                response = send()?;
            }
            if response.status != 201 {
                return Err(push_error("tag the manifest as", tag, &response));
            }
            let text = format!(
                "Tagged: {tag} -> {}/{}:{tag}",
                reference.registry, reference.path
            );
            self.log().write(&text, Level::Info);
        }
        Ok(digest)
    }

    fn send(&self, reference: &Reference, request: Request) -> Result<Response> {
        let response = self
            .session
            .request(request, reference.target(), self.kind)?;
        response.ok_or_else(|| {
            let registry = &reference.registry;
            Error::new(format!(
                "Authenticating with the registry '{registry}' failed."
            ))
        })
    }

    fn push_blob(&self, reference: &Reference, content: &[u8]) -> Result<()> {
        let digest = sha256(content);
        let url = reference.url(&format!("blobs/{digest}"));
        let head = Request {
            method: "HEAD",
            ..Request::get(parse_url(&url)?)
        };
        if self.send(reference, head)?.status == 200 {
            return Ok(());
        }
        let url = parse_url(&reference.url("blobs/uploads/"))?;
        let response = self.send(reference, Request::new("POST", url.clone(), Vec::new()))?;
        let location = response
            .header("location")
            .filter(|_| response.status == 202);
        let Some(location) = location else {
            return Err(push_error("start the upload of", &digest, &response));
        };
        let size = content.len();
        let text = format!("Starting PUT of blob '{digest}' (size={size})");
        self.log().write(&text, Level::Info);
        let mut upload = url
            .join(&location)
            .map_err(|_| Error::new(format!("Invalid URL: {location}")))?;
        upload.query_pairs_mut().append_pair("digest", &digest);
        let request = Request::new("PUT", upload, content.to_vec())
            .header("content-type", "application/octet-stream");
        let response = self.send(reference, request)?;
        if response.status != 201 {
            return Err(push_error("upload", &digest, &response));
        }
        Ok(())
    }

    /// The tags in the registry's order.
    pub fn tags(&self, reference: &Reference) -> Option<Vec<String>> {
        let get = || -> Result<Option<Vec<String>>> {
            let url = reference.url("tags/list");
            let Some(response) = self.get(reference, &url, "application/json")? else {
                self.log().error("Request failed");
                return Ok(None);
            };
            if response.status == 404 {
                return Ok(Some(Vec::new()));
            } else if response.status > 299 {
                self.log().error(&format!(
                    "(!) ERR: Could not fetch published tags for '{}' : {} ",
                    reference.path,
                    response.text()
                ));
                return Ok(None);
            }
            let json: Value =
                serde_json::from_slice(&response.body).map_err(|e| Error::new(e.to_string()))?;
            let tags = json.get("tags").and_then(Value::as_array);
            let tags = tags.map(|t| t.iter().filter_map(Value::as_str));
            Ok(tags.map(|t| t.map(str::to_owned).collect()))
        };
        get().unwrap_or_else(|e| {
            self.log()
                .error(&format!("Failed to parse published versions: {e}"));
            None
        })
    }

    /// The tags that are complete versions, in ascending order.
    pub fn versions(&self, reference: &Reference) -> Option<Vec<(Version, String)>> {
        let tags = self.tags(reference)?.into_iter();
        let mut versions: Vec<_> = tags
            .filter_map(|tag| Some((Version::parse(&tag)?, tag)))
            .collect();
        versions.sort_by(|a, b| a.0.cmp(&b.0));
        let list: Vec<_> = versions.iter().map(|v| &v.1).collect();
        let text = format!(
            "Published versions (sorted) for '{}': {}",
            reference.id,
            stringify_pretty(&json!(list), 2)
        );
        self.log().write(&text, Level::Trace);
        Some(versions)
    }

    /// The archive with a Feature.
    pub fn layer(&self, reference: &Reference, manifest: &Manifest) -> Result<Arc<Vec<u8>>> {
        let digest = manifest.layer_digest()?;
        let url = reference.url(&format!("blobs/{digest}"));
        let blob = memoize(&self.blobs, url.clone(), || {
            let blob = self.fetch_blob(reference, &url, digest);
            let blob = blob.unwrap_or_else(|e| {
                self.log().error(&format!("Error getting blob: Error: {e}"));
                None
            });
            blob.map(Arc::new)
        });
        let resource = &reference.resource;
        blob.ok_or_else(|| Error::new(format!("Failed to download package for {resource}")))
    }

    fn fetch_blob(
        &self,
        reference: &Reference,
        url: &str,
        digest: &str,
    ) -> Result<Option<Vec<u8>>> {
        self.log().write(&format!("blob url: {url}"), Level::Trace);
        let Some(response) = self.get(reference, url, MANIFEST_MEDIA_TYPE)? else {
            self.log().error("Request failed");
            return Ok(None);
        };
        if response.status > 299 {
            let text = response.text();
            self.log()
                .error(&format!("Failed to fetch blob ({url}): {text}"));
            return Ok(None);
        }
        if sha256(&response.body) != digest {
            let resource = &reference.resource;
            return Err(Error::new(format!("Digest did not match for {resource}.")));
        }
        Ok(Some(response.body))
    }

    /// Downloads and extracts a Feature.
    pub fn extract(&self, reference: &Reference, manifest: &Manifest, folder: &Path) -> Result<()> {
        let layer = self.layer(reference, manifest)?;
        let result = archive::extract(&layer, folder, |_| true).map_err(|e| {
            self.log().error(&format!("Error getting blob: Error: {e}"));
            Error::new(format!(
                "Failed to download package for {}",
                reference.resource
            ))
        });
        result.map(drop)
    }

    /// The metadata of a Feature from the manifest, or the archive for older ones.
    pub fn metadata(&self, reference: &Reference, manifest: &Manifest) -> Result<Option<Obj>> {
        let metadata = match manifest.metadata() {
            Some(metadata) => metadata,
            None => {
                let layer = self.layer(reference, manifest)?;
                let file = archive::read(&layer, "devcontainer-feature.json")?;
                file.and_then(|f| jsonc::parse(&String::from_utf8_lossy(&f)))
            }
        };
        Ok(metadata.and_then(|m| match m {
            Value::Object(o) => Some(o),
            _ => None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Option<Reference> {
        Reference::parse(input, None).unwrap()
    }

    // From upstream's containerFeaturesOCI.test.ts.
    #[test]
    fn parses_references() {
        let digest = "sha256:a4cdc44bf9bfdca4d9dd0c5ee1e9a9d8f1a1a6d4d0a7a3b6e5f1ec5ad3ff29f1";
        let with_digest = format!("ghcr.io/devcontainers/features/ruby@{digest}");
        let with_both = format!("ghcr.io/devcontainers/features/ruby:1.2@{digest}");
        let cases = [
            (
                "ghcr.io/devcontainers/features/ruby:1",
                "https",
                "ghcr.io",
                Some("1"),
                None,
            ),
            (
                "ghcr.io/devcontainers/features/ruby",
                "https",
                "ghcr.io",
                Some("latest"),
                None,
            ),
            (
                "GHCR.io/DevContainers/features/ruby:1.2.3",
                "https",
                "ghcr.io",
                Some("1.2.3"),
                None,
            ),
            (
                "docker-mirror.domain.com:8080/devcontainers/features/ruby",
                "https",
                "docker-mirror.domain.com:8080",
                Some("latest"),
                None,
            ),
            (
                "localhost:8001/devcontainers/features/ruby:1.2",
                "http",
                "localhost:8001",
                Some("1.2"),
                None,
            ),
            (&with_digest, "https", "ghcr.io", None, Some(digest)),
            (&with_both, "https", "ghcr.io", Some("1.2"), Some(digest)),
        ];
        for (input, scheme, registry, tag, digest) in cases {
            let r = parse(input).unwrap();
            assert_eq!(
                (r.scheme, r.registry.as_str()),
                (scheme, registry),
                "{input}"
            );
            assert_eq!(
                (r.tag.as_deref(), r.digest.as_deref()),
                (tag, digest),
                "{input}"
            );
            assert_eq!(r.version, digest.or(tag).unwrap());
            assert_eq!(r.path, "devcontainers/features/ruby");
            assert_eq!(
                r.resource,
                format!("{registry}/devcontainers/features/ruby")
            );
            assert_eq!((r.id.as_str(), r.owner.as_str()), ("ruby", "devcontainers"));
            assert_eq!(r.namespace, "devcontainers/features");
        }
        let nested = parse("ghcr.io/a/b/c/d:1").unwrap();
        assert_eq!(
            (nested.namespace.as_str(), nested.id.as_str()),
            ("a/b/c", "d")
        );
    }

    #[test]
    fn rejects_references() {
        for input in [
            "ghcr.io/devcontainers/features/ruby@sha256",
            "ghcr.io/devcontainers/features/ruby@sha512:abc",
            "ghcr.io/devcontainers/features/ruby:a%b",
            "ghcr.io/devcontainers/features/ruby:latest:latest",
            "ghcr.io/devcontainers/features/ru@by:latest",
            "ghcr.io/devco%ntainers/features/ruby:latest",
            "ghcr.io/:latest",
            "ghcr.io",
            "ghcr.io/devcontainers/_features/ruby",
            "ghcr.io/devcontainers/features//ruby",
            "./a/b",
            "ruby",
            "a/ruby",
        ] {
            assert_eq!(parse(input), None, "{input}");
        }
        assert!(Reference::parse("a b/c/d", None).is_err());
    }

    #[test]
    fn uses_http_only_for_localhost() {
        for (registry, scheme) in [
            ("localhost", "http"),
            ("LOCALHOST:5000", "http"),
            ("127.0.0.1:5000", "https"),
            ("registry.example:5000", "https"),
        ] {
            let r = parse(&format!("{registry}/owner/features/test")).unwrap();
            assert_eq!(r.scheme, scheme, "{registry}");
        }
    }

    #[test]
    fn redirects_the_old_namespace() {
        let r = parse("ghcr.io/devcontainers-contrib/features/ruby").unwrap();
        assert_eq!(r.path, "devcontainers-extra/features/ruby");
        assert_eq!(r.owner, "devcontainers-extra");
        assert_eq!(r.resource, "ghcr.io/devcontainers-contrib/features/ruby");
    }
}
