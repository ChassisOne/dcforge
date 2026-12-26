//! HTTP requests with the redirect and proxy behaviour of upstream's `httpRequest.ts`, which uses
//! `follow-redirects` and `proxy-agent`.

use crate::error::{Error, Result};
use crate::log::{Level, Log};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use ureq::http::{self, response::Parts};
use ureq::tls::{parse_pem, Certificate, PemItem, RootCerts, TlsConfig};
use ureq::Agent;
use url::Url;

const MAX_REDIRECTS: usize = 21;
/// Features and Templates are usually below 1 MB.
const MAX_BODY: u64 = 256 << 20;

#[derive(Clone, Debug)]
pub struct Request {
    pub method: &'static str,
    pub url: Url,
    /// With lower-case names.
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    headers: http::HeaderMap,
    pub body: Vec<u8>,
    /// Where the response came from, after redirects.
    pub url: Url,
    pub redirected: bool,
}

impl Request {
    pub fn get(url: Url) -> Self {
        Request {
            method: "GET",
            url,
            headers: vec![("user-agent", "devcontainer".into())],
            body: None,
        }
    }

    /// Sends the content, also if it is empty.
    pub fn new(method: &'static str, url: Url, body: Vec<u8>) -> Self {
        Request {
            method,
            body: Some(body),
            ..Request::get(url)
        }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.set_header(name, Some(value.into()));
        self
    }

    pub fn set_header(&mut self, name: &'static str, value: Option<String>) {
        self.headers.retain(|h| h.0 != name);
        self.headers.extend(value.map(|v| (name, v)));
    }
}

impl Response {
    /// Repeated headers are joined, like in Node.js.
    pub fn header(&self, name: &str) -> Option<String> {
        let values: Vec<_> = self.headers.get_all(name).iter().collect();
        let values = values.iter().map(|v| String::from_utf8_lossy(v.as_bytes()));
        let joined = values.collect::<Vec<_>>().join(", ");
        (!joined.is_empty()).then_some(joined)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).map_err(|_| Error::new(format!("Invalid URL: {url}")))
}

/// The URL for messages, without what can be secret: the password, and the parameters, which can have
/// a signature or token.
pub fn display_url(url: &str) -> String {
    let Ok(mut url) = Url::parse(url) else {
        return url.to_owned();
    };
    if url.password().is_some() || !url.username().is_empty() {
        let _ = url.set_password(None);
        let _ = url.set_username("***");
    }
    if url.query().is_some() {
        url.set_query(Some("***"));
    }
    url.set_fragment(None);
    url.into()
}

/// The host with the port unless it is the default, `URL.host` in JavaScript.
pub fn host(url: &Url) -> String {
    let host = url.host_str().unwrap_or("").to_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// Makes requests, keeping connections open.
#[derive(Default)]
pub struct Client {
    /// By proxy, and whether they use the additional certificates.
    agents: Mutex<HashMap<(Option<String>, bool), Agent>>,
}

impl Client {
    /// Sends a request and returns the response whatever its status is.
    pub fn send(&self, request: &Request, follow_redirects: bool, log: &Log) -> Result<Response> {
        let mut request = request.clone();
        let mut redirects = 0;
        loop {
            if request.url.scheme() == "http" && redirects == 0 {
                log.write("Sending as plain HTTP request", Level::Warning);
            }
            let (parts, body) = self.send_with_retry(&request)?;
            let status = parts.status.as_u16();
            let location = parts.headers.get("location").map(|l| l.as_bytes());
            let location = location.filter(|l| !l.is_empty() && (300..400).contains(&status));
            let Some(location) = location else {
                return Ok(Response {
                    status,
                    headers: parts.headers,
                    body,
                    url: request.url,
                    redirected: redirects > 0,
                });
            };
            redirects += 1;
            if !follow_redirects || redirects > MAX_REDIRECTS {
                return Err(Error::new("Maximum number of redirects exceeded"));
            }
            let location = String::from_utf8_lossy(location);
            let url = request.url.join(&location);
            let url = url.map_err(|_| Error::new(format!("Invalid URL: {location}")))?;
            redirect(&mut request, status, url);
        }
    }

    /// Sends a request and returns the body, failing for other statuses than 2xx.
    pub fn fetch(&self, request: &Request, log: &Log) -> Result<Vec<u8>> {
        let response = self.send(request, true, log)?;
        if response.is_success() {
            return Ok(response.body);
        }
        let status = http::StatusCode::from_u16(response.status).ok();
        let reason = status.and_then(|s| s.canonical_reason()).unwrap_or("");
        Err(Error::new(format!("HTTP {}: {reason}", response.status)))
    }

    /// Tries again when the connection breaks, for example because the server has just closed one
    /// that we kept open.
    fn send_with_retry(&self, request: &Request) -> Result<(Parts, Vec<u8>)> {
        let can_retry = matches!(request.method, "GET" | "HEAD");
        self.send_once(request).or_else(|e| {
            if can_retry && !e.message.contains("timeout") {
                return self.send_once(request);
            }
            Err(e)
        })
    }

    fn send_once(&self, request: &Request) -> Result<(Parts, Vec<u8>)> {
        let proxy = proxy_for(&request.url, &|name| std::env::var(name).ok());
        let run = |extra_certs: bool| {
            let agent = self.agent(proxy.clone(), extra_certs)?;
            // Without the fragment, which the parser does not allow.
            let mut url = request.url.clone();
            url.set_fragment(None);
            let mut builder = http::Request::builder()
                .method(request.method)
                .uri(url.as_str());
            for (name, value) in &request.headers {
                builder = builder.header(*name, value);
            }
            let result = match &request.body {
                Some(body) => builder.body(&body[..]).map(|r| agent.run(r)),
                None => builder.body(()).map(|r| agent.run(r)),
            };
            result
                .map_err(|e| request_error(&request.url, &e))?
                .map_err(|e| request_error(&request.url, &e))
        };
        let response = match run(false) {
            // Nothing has been sent yet at this point.
            Err(e) if is_unknown_issuer(&e) && !extra_certs().is_empty() => run(true),
            result => result,
        };
        let (parts, body) = response?.into_parts();
        let mut content = Vec::new();
        body.into_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut content)
            .map_err(|e| request_error(&request.url, &e))?;
        if content.len() as u64 > MAX_BODY {
            return Err(request_error(&request.url, &"the response is too large"));
        }
        Ok((parts, content))
    }

    fn agent(&self, proxy: Option<String>, extra: bool) -> Result<Agent> {
        let mut agents = self.agents.lock().unwrap();
        let key = (proxy, extra);
        if let Some(agent) = agents.get(&key) {
            return Ok(agent.clone());
        }
        let proxy = key.0.as_deref().map(ureq::Proxy::new).transpose();
        let proxy = proxy.map_err(|e| Error::new(format!("Invalid proxy: {e}")))?;
        let certs = if extra {
            RootCerts::new_with_certs(extra_certs())
        } else {
            // The same as in Node.js.
            RootCerts::WebPki
        };
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(Duration::from_secs(60)))
            // Until the response starts, not for all of it.
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .proxy(proxy)
            .tls_config(TlsConfig::builder().root_certs(certs).build())
            .build();
        let agent = Agent::new_with_config(config);
        agents.insert(key, agent.clone());
        Ok(agent)
    }
}

fn request_error(url: &Url, e: &dyn std::fmt::Display) -> Error {
    Error::new(format!("Request to {} failed: {e}", host(url)))
}

/// Changes the request to the one following a redirect.
fn redirect(request: &mut Request, status: u16, url: Url) {
    let method = request.method;
    if (matches!(status, 301 | 302) && method == "POST")
        || (status == 303 && !matches!(method, "GET" | "HEAD"))
    {
        request.method = "GET";
        request.body = None;
        request.headers.retain(|h| !h.0.starts_with("content-"));
    }
    let (from, to) = (host(&request.url), host(&url));
    let downgraded = url.scheme() != request.url.scheme() && url.scheme() != "https";
    if downgraded || (to != from && !to.ends_with(&format!(".{from}"))) {
        request.set_header("authorization", None);
    }
    request.url = url;
}

/// Whether nobody we know has signed the certificate. All other problems with it are final.
fn is_unknown_issuer(e: &Error) -> bool {
    e.message.contains("UnknownIssuer")
}

/// The system's certificates on Linux, where companies add theirs.
const SYSTEM_CERTS: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
];

/// Certificates of additional authorities: from `NODE_EXTRA_CA_CERTS` like Node.js, from
/// `SSL_CERT_FILE` like OpenSSL, and otherwise those of the system.
fn extra_certs() -> &'static [Certificate<'static>] {
    static CERTS: OnceLock<Vec<Certificate<'static>>> = OnceLock::new();
    CERTS.get_or_init(|| {
        let read = |file: &std::ffi::OsStr| std::fs::read(file).unwrap_or_default();
        let var = |name| std::env::var_os(name).filter(|f| !f.is_empty());
        let mut pem = var("NODE_EXTRA_CA_CERTS").map_or_else(Vec::new, |f| read(&f));
        pem.push(b'\n');
        pem.extend(match var("SSL_CERT_FILE") {
            Some(file) => read(&file),
            None => {
                let files = SYSTEM_CERTS.iter();
                let mut contents = files.filter_map(|f| std::fs::read(f).ok());
                contents.next().unwrap_or_default()
            }
        });
        let items = parse_pem(&pem).filter_map(|item| match item {
            Ok(PemItem::Certificate(cert)) => Some(cert),
            _ => None,
        });
        items.collect()
    })
}

/// The proxy from the environment, ported from `proxy-from-env`.
fn proxy_for(url: &Url, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let get = |name: &str| {
        let value = env(name).filter(|v| !v.is_empty());
        value.or_else(|| env(&name.to_uppercase()).filter(|v| !v.is_empty()))
    };
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    let no_proxy = get("no_proxy").unwrap_or_default().to_lowercase();
    if no_proxy == "*" {
        return None;
    }
    let excluded = no_proxy
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            let (name, only_port) = match entry.rsplit_once(':') {
                Some((name, p)) if !name.is_empty() && p.parse::<u16>().is_ok() => {
                    (name, p.parse().unwrap_or(0))
                }
                _ => (entry, 0),
            };
            if only_port != 0 && only_port != port {
                return false;
            }
            match name.strip_prefix('*') {
                Some(suffix) => host.ends_with(suffix),
                None if name.starts_with('.') => host.ends_with(name),
                None => host == name,
            }
        });
    if excluded {
        return None;
    }
    let scheme = url.scheme();
    let proxy = get(&format!("{scheme}_proxy")).or_else(|| get("all_proxy"))?;
    Some(if proxy.contains("://") {
        proxy
    } else {
        format!("{scheme}://{proxy}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects() {
        let get = |from: &str, to: &str, method, status| {
            let mut r = Request::get(parse_url(from).unwrap())
                .header("authorization", "x")
                .header("content-type", "y");
            r.method = method;
            r.body = Some(vec![1]);
            let to = r.url.join(to).unwrap();
            redirect(&mut r, status, to);
            let names: Vec<_> = r.headers.iter().map(|h| h.0).collect();
            (r.method, r.body.is_some(), names.join(","))
        };
        let same = "user-agent,authorization,content-type".to_owned();
        assert_eq!(get("https://a/x", "/y", "PUT", 307), ("PUT", true, same));
        let get_only = "user-agent,authorization".to_owned();
        for (method, status) in [("POST", 301), ("POST", 302), ("PUT", 303)] {
            let result = get("https://a/x", "https://b.a/y", method, status);
            assert_eq!(result, ("GET", false, get_only.clone()));
        }
        for to in ["https://b/y", "http://a/y", "https://a:1/y", "https://ba/"] {
            let result = get("https://a/x", to, "GET", 302);
            assert_eq!(result.2, "user-agent,content-type", "{to}");
        }
    }

    #[test]
    fn shows_urls_without_secrets() {
        for (url, shown) in [
            ("https://a.b/c:1", "https://a.b/c:1"),
            ("https://u:p@a.b/c", "https://***@a.b/c"),
            ("https://token@a.b/c", "https://***@a.b/c"),
            ("https://a.b/c?sig=s#t", "https://a.b/c?***"),
            ("no URL", "no URL"),
        ] {
            assert_eq!(display_url(url), shown);
        }
    }

    #[test]
    fn retries_broken_connections() {
        use std::io::Write;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            // The first answer ends early.
            for answer in [
                "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nab",
                "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok",
            ] {
                let (mut stream, _) = server.accept().unwrap();
                let _ = stream.read(&mut [0; 1000]);
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        let request = Request::get(parse_url(&url).unwrap());
        let (parts, body) = Client::default().send_with_retry(&request).unwrap();
        assert_eq!((parts.status.as_u16(), &body[..]), (200, &b"ok"[..]));
        thread.join().unwrap();
    }

    #[test]
    fn proxies() {
        let proxy = |url: &str, vars: &[(&str, &str)]| {
            let env = |name: &str| {
                let var = vars.iter().find(|v| v.0 == name);
                var.map(|v| v.1.to_owned())
            };
            proxy_for(&parse_url(url).unwrap(), &env)
        };
        let vars = |no_proxy| [("HTTPS_PROXY", "p:1"), ("no_proxy", no_proxy)];
        assert_eq!(proxy("https://a.b", &vars("")).unwrap(), "https://p:1");
        assert_eq!(proxy("http://a.b", &vars("")), None);
        let all = [("all_proxy", "http://q")];
        assert_eq!(proxy("http://a.b", &all).unwrap(), "http://q");
        for excluded in ["*", "a.b", "x, a.b:443", ".b", "*.b"] {
            assert_eq!(proxy("https://a.b", &vars(excluded)), None, "{excluded}");
        }
        for other in ["b", "a.b:80", "*.c"] {
            assert!(proxy("https://a.b", &vars(other)).is_some(), "{other}");
        }
    }
}
