//! Authentication with OCI registries, ported from upstream's `httpOCIRegistry.ts`.

use crate::error::{Error, Result};
use crate::http::{display_url, host, parse_url, Client, Request, Response};
use crate::js::{get_str, get_truthy, to_js_string, truthy, Obj};
use crate::jsonc;
use crate::log::{Level, Log};
use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use url::Url;

const CROSS_ORIGIN_AUTH_HOSTS: [&str; 5] = [
    "registry-1.docker.io=auth.docker.io",
    "registry.docker.io=auth.docker.io",
    "docker.io=auth.docker.io",
    "index.docker.io=auth.docker.io",
    "registry.gitlab.com=gitlab.com",
];

const DOCKER_HUB_HOSTS: [&str; 4] = [
    "registry-1.docker.io",
    "registry.docker.io",
    "docker.io",
    "index.docker.io",
];

/// `host[:port]` in its normal form.
fn normalize_authority(authority: &str) -> Result<String, String> {
    let invalid = || format!("Invalid authority '{authority}'.");
    let url = Url::parse(&format!("https://{authority}")).map_err(|_| invalid())?;
    let is_empty = |part: Option<&str>| part.unwrap_or("").is_empty();
    let only_host = url.username().is_empty()
        && is_empty(url.password())
        && url.path() == "/"
        && is_empty(url.query())
        && is_empty(url.fragment());
    only_host.then(|| host(&url)).ok_or_else(invalid)
}

/// The authentication hosts that are trusted for each registry.
#[derive(Clone, Debug, Default)]
pub struct AuthHosts(HashMap<String, HashSet<String>>);

impl AuthHosts {
    /// Parses `<registry-host>=<auth-host>` entries.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, String> {
        let mut result: HashMap<_, HashSet<_>> = HashMap::new();
        for entry in entries {
            let entry = entry.as_ref();
            let parts: Vec<_> = entry.split('=').collect();
            let [registry, auth_host] = parts[..] else {
                return Err(invalid_entry(entry));
            };
            if registry.is_empty() || auth_host.is_empty() {
                return Err(invalid_entry(entry));
            }
            let registry = normalize_authority(registry)?;
            let auth_host = normalize_authority(auth_host)?;
            result.entry(registry).or_default().insert(auth_host);
        }
        Ok(AuthHosts(result))
    }

    /// Whether a registry can direct us to this URL to get a token.
    fn allows(&self, realm: &Url, registry: &Url) -> bool {
        let (realm_host, registry_host) = (host(realm), host(registry));
        if realm_host == registry_host {
            return realm.scheme() == "https"
                || realm.scheme() == "http" && realm.host_str() == Some("localhost");
        }
        let trusted = self.0.get(&registry_host);
        realm.scheme() == "https" && trusted.is_some_and(|hosts| hosts.contains(&realm_host))
    }
}

fn invalid_entry(entry: &str) -> String {
    format!("Invalid cross-origin auth host '{entry}'. Expected '<registry-host>=<auth-host>'.")
}

/// Why hardening would block a token realm.
fn blocked_reason(registry: &Url, realm: &Url) -> &'static str {
    if realm.scheme() != "https" {
        return "httpRealm";
    }
    let name = |url: &Url| url.host_str().unwrap_or("").to_lowercase();
    let (registry, realm) = (name(registry), name(realm));
    if realm == registry {
        "differentPort"
    } else if registry.ends_with(&format!(".{realm}")) {
        "parentDomain"
    } else {
        "differentHost"
    }
}

/// Reported as `ociAuthDiagnostics` in the results.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagnostics {
    blocked_kinds: BTreeSet<&'static str>,
    blocked_reasons: BTreeSet<&'static str>,
    registry_redirect: bool,
    auth_server_redirect: bool,
}

impl Diagnostics {
    pub fn to_json(&self) -> Value {
        json!({
            "authLookupWouldBeBlocked": !self.blocked_kinds.is_empty(),
            "authLookupBlockedKinds": self.blocked_kinds,
            "authLookupBlockedReasons": self.blocked_reasons,
            "registryRedirectWouldPreventCredentialForwarding": self.registry_redirect,
            "authServerRedirect": self.auth_server_redirect,
        })
    }
}

/// What credentials are taken from.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    /// `DEVCONTAINERS_OCI_AUTH`: `service1|user1|token1,service2|user2|token2`.
    pub oci_auth: Option<String>,
    pub github_token: Option<String>,
    pub github_host: Option<String>,
    /// The folder of Docker's config.json.
    pub docker_config: PathBuf,
}

impl Environment {
    pub fn from_process() -> Self {
        let get = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        Environment {
            oci_auth: get("DEVCONTAINERS_OCI_AUTH"),
            github_token: get("GITHUB_TOKEN"),
            github_host: get("GITHUB_HOST"),
            docker_config: get("DOCKER_CONFIG")
                .map_or_else(|| home().join(".docker"), PathBuf::from),
        }
    }
}

#[derive(Debug, PartialEq)]
enum Credential {
    /// The base64-encoded `user:token`.
    Basic(String),
    RefreshToken(String),
    /// An entry without a value.
    Empty,
}

fn basic(user: &str, token: &str) -> Credential {
    let text = format!("{user}:{token}");
    Credential::Basic(base64::engine::general_purpose::STANDARD.encode(text))
}

/// The registry a request is for, which decides about credentials.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub scheme: &'a str,
    pub registry: &'a str,
}

impl Target<'_> {
    fn is_origin_of(&self, url: &Url) -> Result<bool> {
        let registry = parse_url(&format!("{}://{}", self.scheme, self.registry))?;
        if url.origin() == registry.origin() {
            return Ok(true);
        }
        let is_docker_hub =
            |u: &Url| u.scheme() == "https" && DOCKER_HUB_HOSTS.contains(&host(u).as_str());
        Ok(is_docker_hub(url) && is_docker_hub(&registry))
    }
}

/// Access to registries with what is remembered between requests.
pub struct Session {
    pub client: Client,
    pub log: Log,
    pub env: Environment,
    hardening: bool,
    auth_hosts: AuthHosts,
    /// `authorization` headers by registry.
    cached_auth: Mutex<HashMap<String, String>>,
    diagnostics: Mutex<Diagnostics>,
}

impl Session {
    pub fn new(log: Log, env: Environment, hardening: bool, auth_hosts: &[String]) -> Result<Self> {
        let entries = CROSS_ORIGIN_AUTH_HOSTS.map(str::to_owned);
        let entries = [&entries, auth_hosts].concat();
        Ok(Session {
            client: Client::default(),
            log,
            env,
            hardening,
            auth_hosts: AuthHosts::parse(&entries).map_err(Error::new)?,
            cached_auth: Mutex::default(),
            diagnostics: Mutex::default(),
        })
    }

    pub fn diagnostics(&self) -> Value {
        self.diagnostics.lock().unwrap().to_json()
    }

    fn trace(&self, text: &str) {
        self.log.write(&format!("[httpOci] {text}"), Level::Trace);
    }

    fn error(&self, text: &str) {
        self.token_error(&format!("ERR: {text}"));
    }

    fn token_error(&self, text: &str) {
        self.log.error(&format!("[httpOci] {text}"));
    }

    /// Sends a request, and again with credentials if the registry asks for them. The `kind` is
    /// what is looked up, for the diagnostics. Returns `None` if authenticating failed.
    pub fn request(
        &self,
        mut request: Request,
        target: Target,
        kind: &'static str,
    ) -> Result<Option<Response>> {
        let registry = target.registry;
        let requested_origin = target.is_origin_of(&request.url)?;
        if self.hardening && !requested_origin {
            request.set_header("authorization", None);
        }
        let cached = self.cached_auth.lock().unwrap().get(registry).cloned();
        let cached = cached.filter(|_| !self.hardening || requested_origin);
        if cached.is_some() {
            request.set_header("authorization", cached);
        }
        let first = self.client.send(&request, true, &self.log)?;
        let shown = display_url(request.url.as_str());
        self.trace(&format!("{}: {shown}", first.status));
        if !matches!(first.status, 401 | 403) {
            return Ok(Some(first));
        }

        let from_registry = requested_origin && target.is_origin_of(&first.url)?;
        if !from_registry {
            let mut diagnostics = self.diagnostics.lock().unwrap();
            if !std::mem::replace(&mut diagnostics.registry_redirect, true) {
                self.log_diagnostic(&format!(
                    "Request to '{}' with authentication challenge from '{}' would prevent \
                     forwarding registry '{registry}' credentials with OCI auth hardening.",
                    host(&request.url),
                    host(&first.url)
                ));
            }
        }
        let may_use_credentials = !self.hardening || from_registry;
        let Some(challenge) = first.header("www-authenticate") else {
            self.error("Server did not provide instructions to authentiate! (Required: A 'WWW-Authenticate' Header)");
            return Ok(None);
        };
        let method = challenge.split(' ').next().unwrap_or("");
        let authorization = match method.to_lowercase().as_str() {
            "basic" => self.basic_authorization(target, may_use_credentials, &first.url),
            "bearer" => {
                self.bearer_authorization(target, may_use_credentials, &first.url, &challenge, kind)
            }
            _ => {
                self.error(&format!("Unsupported authentication mode '{method}'"));
                None
            }
        };
        let Some(authorization) = authorization else {
            return Ok(None);
        };
        request.set_header("authorization", Some(authorization.clone()));
        let second = self.client.send(&request, true, &self.log)?;
        self.trace(&format!(
            "{} on reattempt after auth: {shown}",
            second.status
        ));
        if second.status != 401 && may_use_credentials {
            let mut cached_auth = self.cached_auth.lock().unwrap();
            cached_auth.insert(registry.to_owned(), authorization);
        }
        Ok(Some(second))
    }

    fn log_diagnostic(&self, text: &str) {
        let text = format!("[httpOci] OCI auth diagnostics: {text}");
        self.log.write(&text, Level::Info);
    }

    fn basic_authorization(
        &self,
        target: Target,
        may_use_credentials: bool,
        from: &Url,
    ) -> Option<String> {
        let registry = target.registry;
        if !may_use_credentials {
            self.error(&format!(
                "Refusing to send registry '{registry}' credentials to '{}'.",
                host(from)
            ));
            return None;
        }
        if let Some(Credential::Basic(credential)) = self.credential(registry) {
            return Some(format!("Basic {credential}"));
        }
        self.error(&format!(
            "No basic auth credentials to send for registry service '{registry}'"
        ));
        None
    }

    fn bearer_authorization(
        &self,
        target: Target,
        may_use_credentials: bool,
        from: &Url,
        challenge: &str,
        kind: &'static str,
    ) -> Option<String> {
        let parameter = |name: &str| {
            let regex = Regex::new(&format!("{name}=\"([^\"]+)\"")).unwrap();
            Some(regex.captures(challenge)?[1].to_owned())
        };
        let (Some(realm), Some(service)) = (parameter("realm"), parameter("service")) else {
            self.trace(&format!(
                "WWW-Authenticate header is not in expected format. Got:  {challenge}"
            ));
            return None;
        };
        let scope = parameter("scope").unwrap_or_default();
        let realm_url = match parse_url(&realm) {
            Ok(url) => url,
            Err(e) => {
                self.error(&e.message);
                return None;
            }
        };
        if !self.auth_hosts.allows(&realm_url, from) {
            self.record_blocked(kind, from, &realm_url);
            if self.hardening {
                self.cached_auth.lock().unwrap().remove(target.registry);
                let (registry, auth_host) = (host(from), host(&realm_url));
                let hint = if realm_url.scheme() == "https" {
                    format!(" Use '--allow-cross-origin-auth-host {registry}={auth_host}' to trust this registry-to-auth-host mapping.")
                } else {
                    String::new()
                };
                self.error(&format!("Registry '{registry}' requested authentication from untrusted realm '{realm}'.{hint}"));
                return None;
            }
        }
        let credential = may_use_credentials
            .then(|| self.credential(target.registry))
            .flatten();
        let token = self.fetch_token(&realm_url, &service, &scope, credential);
        if token.is_none() {
            self.error("Failed to fetch Bearer token from registry.");
        }
        Some(format!("Bearer {}", token?))
    }

    fn record_blocked(&self, kind: &'static str, registry: &Url, realm: &Url) {
        let reason = blocked_reason(registry, realm);
        let mut diagnostics = self.diagnostics.lock().unwrap();
        let new_kind = diagnostics.blocked_kinds.insert(kind);
        let new_reason = diagnostics.blocked_reasons.insert(reason);
        if new_kind || new_reason {
            self.log_diagnostic(&format!(
                "Authentication lookup for {kind} from registry '{}' to realm origin '{}' would be blocked by OCI auth hardening ({reason}).",
                host(registry),
                realm.origin().ascii_serialization()
            ));
        }
    }

    /// https://docs.docker.com/registry/spec/auth/token/#requesting-a-token
    fn fetch_token(
        &self,
        realm: &Url,
        service: &str,
        scope: &str,
        credential: Option<Credential>,
    ) -> Option<String> {
        let anonymous =
            || Request::get(with_query(realm, &[("service", service), ("scope", scope)]));
        let (request, sent_credentials) = match credential {
            Some(Credential::RefreshToken(token)) => {
                let body = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("client_id", "devcontainer")
                    .append_pair("grant_type", "refresh_token")
                    .append_pair("service", service)
                    .append_pair("scope", scope)
                    .append_pair("refresh_token", &token)
                    .finish();
                let mut request = Request::get(realm.clone())
                    .header("content-type", "application/x-www-form-urlencoded");
                request.method = "POST";
                request.body = Some(body.into_bytes());
                (request, true)
            }
            Some(Credential::Basic(credential)) => {
                let authorization = format!("Basic {credential}");
                (anonymous().header("authorization", authorization), true)
            }
            _ => (anonymous(), false),
        };
        self.trace(&format!(
            "Attempting to fetch bearer token from:  {}",
            request.url
        ));
        let send = |request: &Request| -> Result<Response> {
            let response = self.client.send(request, !self.hardening, &self.log)?;
            self.record_redirect(&request.url, &response);
            Ok(response)
        };
        let response = send(&request).and_then(|response| {
            if !sent_credentials || !matches!(response.status, 401 | 403) {
                return Ok(response);
            }
            let text = format!(
                "[httpOci] {}: Credentials for '{service}' may be expired. Attempting request anonymously.",
                response.status
            );
            self.log.write(&text, Level::Info);
            send(&anonymous())
        });
        let response = match response {
            Ok(response) => response,
            Err(e) => {
                self.token_error(&format!(
                    "Failed to request bearer token for '{service}': {e}"
                ));
                return None;
            }
        };
        if response.status > 299 {
            self.token_error(&format!(
                "{}: Failed to fetch bearer token for '{service}': {}",
                response.status,
                response.text()
            ));
            return None;
        }
        let json: Option<Value> = serde_json::from_slice(&response.body).ok();
        let object = json.as_ref().and_then(Value::as_object);
        // GHCR uses `token`, ACR uses `access_token`.
        let token = object.and_then(|o| get_str(o, "token").or(get_str(o, "access_token")));
        if token.is_none() {
            self.token_error(&format!(
                "Unexpected bearer token response format for '{service}'"
            ));
        }
        token.map(str::to_owned)
    }

    fn record_redirect(&self, requested: &Url, response: &Response) {
        let mut diagnostics = self.diagnostics.lock().unwrap();
        if response.redirected && !std::mem::replace(&mut diagnostics.auth_server_redirect, true) {
            let origin = |url: &Url| url.origin().ascii_serialization();
            let (from, to) = (origin(requested), origin(&response.url));
            let description = if from == to {
                format!("within origin '{from}'")
            } else {
                format!("from origin '{from}' to '{to}'")
            };
            self.log_diagnostic(&format!(
                "Authentication server redirected a token request {description}."
            ));
        }
    }

    /// The credential for a registry, `None` for anonymous access.
    fn credential(&self, registry: &str) -> Option<Credential> {
        let env = &self.env;
        for context in env.oci_auth.iter().flat_map(|a| a.split(',')) {
            let mut fields = context.split('|');
            if fields.next() == Some(registry) {
                self.trace(&format!(
                    "Using match from DEVCONTAINERS_OCI_AUTH for registry '{registry}'"
                ));
                let mut field = || fields.next().unwrap_or("undefined");
                let user = field();
                return Some(basic(user, field()));
            }
        }
        if let Some(credential) = self.docker_credential(registry) {
            return Some(credential);
        }
        let host = env.github_host.as_deref().unwrap_or("github.com");
        if let Some(token) = env.github_token.as_deref() {
            if registry == "ghcr.io" && host == "github.com" {
                self.trace("Using environment GITHUB_TOKEN for auth");
                return Some(basic("USERNAME", token));
            }
        }
        self.trace(&format!(
            "No authentication credentials found for registry '{registry}'. Accessing anonymously."
        ));
        None
    }

    /// From Docker's config.json or a credential helper.
    fn docker_credential(&self, registry: &str) -> Option<Credential> {
        let file = self.env.docker_config.join("config.json");
        let content = std::fs::read(&file).ok();
        let config = content.map(|c| jsonc::parse(&String::from_utf8_lossy(&c)));
        let config = match config {
            Some(Some(Value::Object(config))) => config,
            Some(_) => {
                self.trace("Failed to read docker config.json");
                return None;
            }
            None => Obj::new(),
        };
        let object = |key: &str| config.get(key).and_then(Value::as_object);
        let helpers = object("credHelpers").filter(|o| !o.is_empty());
        let auths = object("auths").filter(|o| !o.is_empty());
        let store = get_str(&config, "credsStore");
        let helper = helpers.and_then(|h| get_str(h, registry)).or(store);
        if let Some(credential) = helper.and_then(|h| self.helper_credential(registry, h)) {
            return Some(credential);
        }
        let entry = auths
            .and_then(|a| get_truthy(a, registry))
            .and_then(Value::as_object);
        if let Some(entry) = entry {
            self.trace(&format!(
                "Found auths entry in '{}' for registry '{registry}'",
                file.display()
            ));
            // Seen after `az acr login -n <registry>`.
            return Some(match get_str(entry, "identitytoken") {
                Some(token) => Credential::RefreshToken(token.to_owned()),
                None => get_str(entry, "auth")
                    .map_or(Credential::Empty, |a| Credential::Basic(a.to_owned())),
            });
        }
        if helpers.is_some() || auths.is_some() || store.is_some() {
            return None;
        }
        let default = if cfg!(target_os = "macos") {
            "osxkeychain"
        } else if exists_in_path("pass") {
            "pass"
        } else {
            "secret"
        };
        self.helper_credential(registry, default)
    }

    fn helper_credential(&self, registry: &str, helper: &str) -> Option<Credential> {
        self.trace(&format!("Invoking credential helper '{helper}'"));
        let run = || -> std::io::Result<Option<Vec<u8>>> {
            let mut child = Command::new(format!("docker-credential-{helper}"))
                .arg("get")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            // It can end without reading this.
            let _ = child.stdin.take().unwrap().write_all(registry.as_bytes());
            let output = child.wait_with_output()?;
            Ok(output.status.success().then_some(output.stdout))
        };
        let output = run().ok().flatten().filter(|o| !o.is_empty());
        let Some(output) = output else {
            self.trace(&format!(
                "Failed to query for '{registry}' credential from 'docker-credential-{helper}'"
            ));
            return None;
        };
        let (Some(Value::Object(result)), 0) =
            jsonc::parse_with_errors(&String::from_utf8_lossy(&output))
        else {
            let text = format!("[httpOci] Credential helper {helper} returned non-JSON response for registry '{registry}'");
            self.log.write(&text, Level::Warning);
            return None;
        };
        let field = |name| {
            result
                .get(name)
                .map_or_else(|| "undefined".into(), to_js_string)
        };
        let (user, secret) = (field("Username"), field("Secret"));
        if user != "<token>" {
            return Some(basic(&user, &secret));
        }
        Some(if result.get("Secret").is_some_and(truthy) {
            Credential::RefreshToken(secret)
        } else {
            Credential::Empty
        })
    }
}

fn exists_in_path(name: &str) -> bool {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':').any(|p| Path::new(p).join(name).is_file())
}

/// Sets query parameters, keeping the other ones.
fn with_query(url: &Url, parameters: &[(&str, &str)]) -> Url {
    let mut all: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    for (name, value) in parameters {
        let mut found = false;
        all.retain_mut(|p| {
            let keep = p.0 != *name || !found;
            if p.0 == *name {
                found = true;
                p.1 = value.to_string();
            }
            keep
        });
        if !found {
            all.push((name.to_string(), value.to_string()));
        }
    }
    let mut url = url.clone();
    url.query_pairs_mut().clear().extend_pairs(all);
    url
}

/// Ported from upstream's httpOCIRegistry.test.ts.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Format;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::Arc;

    fn url(s: &str) -> Url {
        parse_url(s).unwrap()
    }

    #[test]
    fn token_realms() {
        let entries = [
            &CROSS_ORIGIN_AUTH_HOSTS[..],
            &["registry.example=auth.example"],
        ];
        let hosts = AuthHosts::parse(&entries.concat()).unwrap();
        for (realm, registry, expected) in [
            (
                "https://registry.example/token",
                "https://registry.example/v2/",
                true,
            ),
            (
                "https://REGISTRY.EXAMPLE/token",
                "https://registry.example/v2/",
                true,
            ),
            (
                "https://registry.example/token",
                "https://registry.example:443/v2/",
                true,
            ),
            (
                "https://registry.example:8443/token",
                "https://registry.example:8443/v2/",
                true,
            ),
            (
                "https://registry.example:8443/token",
                "https://registry.example/v2/",
                false,
            ),
            (
                "http://registry.example/token",
                "https://registry.example/v2/",
                false,
            ),
            (
                "http://localhost:5000/token",
                "https://localhost:5000/v2/",
                true,
            ),
            (
                "http://localhost:5001/token",
                "https://localhost:5000/v2/",
                false,
            ),
            (
                "https://auth.docker.io/token",
                "https://registry-1.docker.io/v2/",
                true,
            ),
            (
                "https://auth.docker.io/token",
                "https://docker.io/v2/",
                true,
            ),
            (
                "https://auth.docker.io/token",
                "https://attacker.example/v2/",
                false,
            ),
            (
                "http://auth.docker.io/token",
                "https://registry-1.docker.io/v2/",
                false,
            ),
            (
                "https://gitlab.com/jwt/auth",
                "https://registry.gitlab.com/v2/",
                true,
            ),
            (
                "https://gitlab.com/jwt/auth",
                "https://attacker.example/v2/",
                false,
            ),
            ("https://ghcr.io/token", "https://ghcr.io/v2/", true),
            (
                "https://ghcr.io/token",
                "https://containers.example/v2/",
                false,
            ),
            (
                "https://auth.docker.io.attacker.example/token",
                "https://registry-1.docker.io/v2/",
                false,
            ),
            (
                "https://auth.docker.io:8443/token",
                "https://registry-1.docker.io/v2/",
                false,
            ),
            (
                "http://127.0.0.1/token",
                "https://attacker.example/v2/",
                false,
            ),
            (
                "http://169.254.169.254/token",
                "https://attacker.example/v2/",
                false,
            ),
            (
                "https://auth.example/token",
                "https://registry.example/v2/",
                true,
            ),
        ] {
            assert_eq!(
                hosts.allows(&url(realm), &url(registry)),
                expected,
                "{realm} {registry}"
            );
        }
    }

    #[test]
    fn blocked_reasons() {
        for (realm, registry, expected) in [
            (
                "http://registry.example/token",
                "https://registry.example/v2/",
                "httpRealm",
            ),
            (
                "http://auth.example/token",
                "https://registry.example/v2/",
                "httpRealm",
            ),
            (
                "https://registry.example:8443/token",
                "https://registry.example/v2/",
                "differentPort",
            ),
            (
                "https://gitlab.example/jwt/auth",
                "https://gitlab.example:5050/v2/",
                "differentPort",
            ),
            (
                "https://gitlab.example/jwt/auth",
                "https://registry.gitlab.example/v2/",
                "parentDomain",
            ),
            (
                "https://gitlab.example/jwt/auth",
                "https://notgitlab.example/v2/",
                "differentHost",
            ),
            (
                "https://docker-auth.example/auth",
                "https://docker.example/v2/",
                "differentHost",
            ),
            (
                "https://registry.example.attacker.example/token",
                "https://registry.example/v2/",
                "differentHost",
            ),
        ] {
            assert_eq!(
                blocked_reason(&url(registry), &url(realm)),
                expected,
                "{realm} {registry}"
            );
        }
    }

    #[test]
    fn auth_host_entries() {
        let hosts = AuthHosts::parse(&["REGISTRY.EXAMPLE:8443=AUTH.EXAMPLE:9443"]).unwrap();
        assert!(hosts.0["registry.example:8443"].contains("auth.example:9443"));
        for entry in [
            "auth.example",
            "=auth.example",
            "registry.example=",
            "https://registry.example=auth.example",
            "registry.example=https://auth.example",
            "registry.example/path=auth.example",
        ] {
            assert!(AuthHosts::parse(&[entry]).is_err(), "{entry}");
        }
    }

    #[test]
    fn registry_origins() {
        let https = |registry| Target {
            scheme: "https",
            registry,
        };
        let is_origin = |u: &str, registry| https(registry).is_origin_of(&url(u)).unwrap();
        assert!(is_origin(
            "https://registry.example/v2/",
            "registry.example"
        ));
        assert!(!is_origin(
            "https://uploads.example/v2/",
            "registry.example"
        ));
        assert!(!is_origin(
            "http://registry.example/v2/",
            "registry.example"
        ));
        assert!(is_origin("https://docker.io/v2/", "docker.io"));
        assert!(is_origin("https://registry-1.docker.io/v2/", "docker.io"));
    }

    struct Received {
        method: String,
        path: String,
        authorization: Option<String>,
        body: String,
        port: u16,
    }

    /// The status, a header and the body.
    type Reply = (u16, Option<(&'static str, String)>, String);
    type Requests = Arc<Mutex<Vec<Received>>>;

    /// Starts a server for the test, returning its port and the received requests.
    fn serve(reply: impl Fn(&Received, usize) -> Reply + Send + 'static) -> (u16, Requests) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Requests::default();
        let result = (port, requests.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut line = || {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    line.trim_end().to_owned()
                };
                let first = line();
                let mut parts = first.split(' ').map(str::to_owned);
                let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let headers: Vec<_> = std::iter::from_fn(|| Some(line()).filter(|l| !l.is_empty()))
                    .map(|l| {
                        let (name, value) = l.split_once(": ").unwrap();
                        (name.to_lowercase(), value.to_owned())
                    })
                    .collect();
                let header = |name| {
                    let header = headers.iter().find(|h| h.0 == name);
                    header.map(|h| h.1.clone())
                };
                let length = header("content-length").map_or(0, |l| l.parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let received = Received {
                    method,
                    path,
                    authorization: header("authorization"),
                    body: String::from_utf8(body).unwrap(),
                    port,
                };
                let count = requests.lock().unwrap().len();
                let (status, header, body) = reply(&received, count);
                requests.lock().unwrap().push(received);
                let header = header.map_or(String::new(), |(n, v)| format!("{n}: {v}\r\n"));
                let length = body.len();
                let text = format!(
                    "HTTP/1.1 {status} X\r\n{header}content-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
                reader.get_mut().write_all(text.as_bytes()).unwrap();
            }
        });
        result
    }

    fn challenge(realm: &str) -> Reply {
        let value =
            format!(r#"Bearer realm="{realm}",service="a.example",scope="repository:test:pull""#);
        (401, Some(("WWW-Authenticate", value)), String::new())
    }

    fn token(token: &str) -> Reply {
        (200, None, json!({ "token": token }).to_string())
    }

    fn redirect(url: String) -> Reply {
        (307, Some(("location", url)), String::new())
    }

    fn session(oci_auth: Option<String>, hardening: bool) -> Session {
        // Without this folder, so that the machine's configuration is not used. The entry avoids
        // the default credential helper.
        let folder = std::env::temp_dir().join("dcforge-auth-test");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("config.json"), r#"{"auths":{"x":{}}}"#).unwrap();
        let env = Environment {
            oci_auth,
            docker_config: folder,
            ..Default::default()
        };
        let log = Log::new(Level::Error, Format::Text, Vec::new());
        Session::new(log, env, hardening, &[]).unwrap()
    }

    fn request(session: &Session, method: &'static str, url: &str, target: Target) -> Option<u16> {
        let mut request = Request::get(parse_url(url).unwrap());
        request.method = method;
        request.body = (method == "PUT").then(|| b"blob".to_vec());
        let response = session.request(request, target, "feature").unwrap();
        response.map(|r| r.status)
    }

    fn get(session: &Session, registry: &str) -> Option<u16> {
        let url = format!("http://{registry}/v2/test/features/manifests/latest");
        let scheme = "http";
        request(session, "GET", &url, Target { scheme, registry })
    }

    const REGISTRY: Target = Target {
        scheme: "https",
        registry: "registry.example",
    };

    #[test]
    fn does_not_forward_credentials_to_other_origins() {
        let (port, requests) = serve(|r, _| match r.authorization.as_deref() {
            _ if r.path.starts_with("/token") => token("upload-token"),
            Some("Bearer upload-token") => (201, None, String::new()),
            _ => challenge(&format!("http://localhost:{}/token", r.port)),
        });
        let session = session(Some("registry.example|user|secret".into()), true);
        let original = "Bearer original".to_owned();
        let cached = || session.cached_auth.lock().unwrap().clone();
        let entry = ("registry.example".to_owned(), original);
        session.cached_auth.lock().unwrap().extend([entry]);
        let before = cached();
        let url = format!("http://localhost:{port}/upload");
        assert_eq!(request(&session, "PUT", &url, REGISTRY), Some(201));
        let requests = requests.lock().unwrap();
        let seen: Vec<_> = requests
            .iter()
            .map(|r| r.authorization.as_deref())
            .collect();
        assert_eq!(seen, [None, None, Some("Bearer upload-token")]);
        assert_eq!(
            (requests[1].method.as_str(), requests[2].body.as_str()),
            ("GET", "blob")
        );
        assert_eq!(cached(), before);
        assert!(session.diagnostics.lock().unwrap().registry_redirect);
    }

    #[test]
    fn does_not_answer_a_basic_challenge_of_another_origin() {
        let (port, requests) = serve(|_, _| {
            let header = (
                "WWW-Authenticate",
                r#"Basic realm="uploads.example""#.into(),
            );
            (401, Some(header), String::new())
        });
        let session = session(Some("registry.example|user|secret".into()), true);
        let url = format!("http://localhost:{port}/upload");
        assert_eq!(request(&session, "PUT", &url, REGISTRY), None);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].authorization, None);
        assert!(session.diagnostics.lock().unwrap().registry_redirect);
    }

    #[test]
    fn answers_a_basic_challenge() {
        let (port, requests) = serve(|r, _| match r.authorization {
            Some(_) => (200, None, String::new()),
            None => (
                401,
                Some(("WWW-Authenticate", "basic".into())),
                String::new(),
            ),
        });
        let registry = format!("localhost:{port}");
        let session = session(Some(format!("other|a|b,{registry}|user|secret")), true);
        assert_eq!(get(&session, &registry), Some(200));
        // Remembered.
        assert_eq!(get(&session, &registry), Some(200));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].authorization.as_deref(),
            Some("Basic dXNlcjpzZWNyZXQ=")
        );
    }

    #[test]
    fn does_not_request_a_rejected_realm() {
        let (token_port, tokens) = serve(|_, _| token("internal-secret"));
        let (port, requests) = serve(move |r, _| match r.path.as_str() {
            path if path.contains("image") => challenge("https://127.0.0.1:1/token"),
            _ => challenge(&format!("http://localhost:{token_port}/token")),
        });
        let session = session(None, true);
        let registry = format!("127.0.0.1:{port}");
        let lookup = |path: &str, kind| {
            let request = Request::get(url(&format!("http://{registry}/v2/{path}")));
            let target = Target {
                scheme: "http",
                registry: &registry,
            };
            assert!(session.request(request, target, kind).unwrap().is_none());
        };
        lookup("test/image", "image");
        lookup("test/features", "feature");
        lookup("test/image", "feature");
        assert_eq!(requests.lock().unwrap().len(), 3);
        assert!(tokens.lock().unwrap().is_empty());
        assert!(session.cached_auth.lock().unwrap().is_empty());
        let expected = json!({
            "authLookupWouldBeBlocked": true,
            "authLookupBlockedKinds": ["feature", "image"],
            "authLookupBlockedReasons": ["differentPort", "httpRealm"],
            "registryRedirectWouldPreventCredentialForwarding": false,
            "authServerRedirect": false,
        });
        assert_eq!(session.diagnostics(), expected);
    }

    #[test]
    fn reports_diagnostics_without_hardening() {
        let (target_port, targets) = serve(|_, _| token("t"));
        let (token_port, tokens) =
            serve(move |_, _| redirect(format!("http://localhost:{target_port}/token")));
        let (challenge_port, challenges) =
            serve(move |_, _| challenge(&format!("http://localhost:{token_port}/token")));
        let (port, requests) =
            serve(move |r, _| redirect(format!("http://localhost:{challenge_port}{}", r.path)));
        let session = session(None, false);
        assert_eq!(get(&session, &format!("127.0.0.1:{port}")), Some(401));
        let counts = [&requests, &challenges, &tokens, &targets].map(|r| r.lock().unwrap().len());
        assert_eq!(counts, [2, 2, 1, 1]);
        let expected = json!({
            "authLookupWouldBeBlocked": true,
            "authLookupBlockedKinds": ["feature"],
            "authLookupBlockedReasons": ["httpRealm"],
            "registryRedirectWouldPreventCredentialForwarding": true,
            "authServerRedirect": true,
        });
        assert_eq!(session.diagnostics(), expected);
    }

    #[test]
    fn does_not_remember_a_token_of_a_redirected_challenge() {
        let (other_port, others) = serve(|r, count| match count {
            1 => token("t"),
            2 => (200, None, String::new()),
            _ => challenge(&format!("http://localhost:{}/token", r.port)),
        });
        let (port, requests) =
            serve(move |r, _| redirect(format!("http://localhost:{other_port}{}", r.path)));
        let session = session(None, true);
        let registry = format!("localhost:{port}");
        let target = Target {
            scheme: "http",
            registry: &registry,
        };
        let status = request(
            &session,
            "PUT",
            &format!("http://{registry}/upload"),
            target,
        );
        assert_eq!(status, Some(200));
        assert_eq!(
            (requests.lock().unwrap().len(), others.lock().unwrap().len()),
            (2, 3)
        );
        assert!(session.cached_auth.lock().unwrap().is_empty());
        assert!(session.diagnostics.lock().unwrap().registry_redirect);
    }

    #[test]
    fn ignores_redirects_without_a_challenge() {
        let (content_port, _) = serve(|_, _| (200, None, "blob".into()));
        let (port, _) =
            serve(move |_, _| redirect(format!("http://localhost:{content_port}/blob")));
        let session = session(None, false);
        assert_eq!(get(&session, &format!("127.0.0.1:{port}")), Some(200));
        assert_eq!(*session.diagnostics.lock().unwrap(), Diagnostics::default());
    }

    #[test]
    fn exchanges_a_refresh_token() {
        let (port, requests) = serve(|r, _| match r.authorization.as_deref() {
            _ if r.path.starts_with("/token") => token("t"),
            Some("Bearer t") => (200, None, String::new()),
            _ => challenge(&format!("http://localhost:{}/token", r.port)),
        });
        let mut session = session(None, true);
        let registry = format!("localhost:{port}");
        let folder = session.env.docker_config.join("refresh");
        std::fs::create_dir_all(&folder).unwrap();
        let config = json!({"auths": {&registry: {"auth": "", "identitytoken": "a&b"}}});
        std::fs::write(folder.join("config.json"), config.to_string()).unwrap();
        session.env.docker_config = folder;
        assert_eq!(get(&session, &registry), Some(200));
        let requests = requests.lock().unwrap();
        assert_eq!((requests.len(), requests[1].method.as_str()), (3, "POST"));
        assert_eq!(
            requests[1].body,
            "client_id=devcontainer&grant_type=refresh_token&service=a.example&scope=repository%3Atest%3Apull&refresh_token=a%26b"
        );
    }

    #[test]
    fn does_not_follow_redirects_of_a_realm() {
        let (target_port, targets) = serve(|_, _| token("internal-secret"));
        let (port, requests) = serve(move |r, _| match r.path.starts_with("/token") {
            true => redirect(format!("http://localhost:{target_port}/token")),
            false => challenge(&format!("http://localhost:{}/token", r.port)),
        });
        let registry = format!("localhost:{port}");
        let session = session(Some(format!("{registry}|user|token")), true);
        assert_eq!(get(&session, &registry), None);
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert!(targets.lock().unwrap().is_empty());
    }

    #[test]
    fn encodes_the_service_and_scope() {
        let (service, scope) = (
            "r&injected=service#f",
            "repository:test:pull&injected=scope#f",
        );
        let (port, requests) = serve(move |r, _| match r.authorization.as_deref() {
            _ if r.path.starts_with("/token") => token("t"),
            Some("Bearer t") => (200, None, String::new()),
            _ => {
                let realm = format!("http://localhost:{}/token?existing=value#fragment", r.port);
                let value =
                    format!(r#"Bearer realm="{realm}",service="{service}",scope="{scope}""#);
                (401, Some(("WWW-Authenticate", value)), String::new())
            }
        });
        let registry = format!("localhost:{port}");
        let session = session(Some(format!("{registry}|user|token")), false);
        assert_eq!(get(&session, &registry), Some(200));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let token_url = url(&format!("http://localhost{}", requests[1].path));
        let query: Vec<_> = token_url.query_pairs().into_owned().collect();
        let expected = [
            ("existing", "value"),
            ("service", service),
            ("scope", scope),
        ];
        assert_eq!(query, expected.map(|(k, v)| (k.to_owned(), v.to_owned())));
    }

    #[test]
    fn retries_expired_credentials_anonymously() {
        let (port, requests) = serve(|r, _| match r.authorization.as_deref() {
            Some("Bearer t") => (200, None, String::new()),
            Some(_) if r.path.starts_with("/token") => (403, None, String::new()),
            _ if r.path.starts_with("/token") => token("t"),
            _ => challenge(&format!("http://localhost:{}/token", r.port)),
        });
        let registry = format!("localhost:{port}");
        let session = session(Some(format!("{registry}|user|expired")), true);
        assert_eq!(get(&session, &registry), Some(200));
        assert_eq!(requests.lock().unwrap().len(), 4);
    }
}
