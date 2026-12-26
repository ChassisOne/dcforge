//! `devcontainer port-forward`, which upstream does not have: Forwards local ports to the container
//! until it is interrupted. https://github.com/devcontainers/cli/issues/22
//!
//! There is no connection to the container's network from everywhere, for example with Docker
//! Desktop, and ports can't be published later. Therefore each connection goes through its own
//! `docker exec`, where a script connects to the port. This also reaches servers that only listen on
//! the container's `localhost`.

use crate::cli::Found;
use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::js::{get_str, get_truthy, str_list, to_js_string, Obj};
use crate::log::{Level, Log};
use crate::metadata::{self, Metadata};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SCRIPT: &str = include_str!("../assets/portForward.sh");

/// A port of the container, or of another host that the container can reach.
#[derive(Clone, Debug, PartialEq)]
struct Forward {
    /// The local port if it is requested, 0 for any.
    local: Option<u16>,
    host: String,
    port: u16,
}

impl Forward {
    /// Parses `[local:][host:]port`.
    fn parse(text: &str) -> Option<Self> {
        let number = |p: &str| p.parse::<u16>().ok();
        let parts: Vec<_> = text.split(':').collect();
        let (local, host, port) = match parts[..] {
            [port] => (None, "localhost", port),
            [first, port] => match number(first) {
                Some(local) => (Some(local), "localhost", port),
                None => (None, first, port),
            },
            [local, host, port] => (Some(number(local)?), host, port),
            _ => return None,
        };
        let is_valid = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        let is_valid = !host.is_empty() && !host.starts_with('-') && host.chars().all(is_valid);
        let port = number(port).filter(|p| is_valid && *p != 0)?;
        // What a server listens on is not something to connect to.
        let host = match host {
            "127.0.0.1" | "0.0.0.0" => "localhost",
            host => host,
        };
        Some(Forward {
            local,
            host: host.to_owned(),
            port,
        })
    }

    fn parse_all(ports: &[String]) -> Result<Vec<Self>> {
        let mut result = Vec::new();
        for port in ports {
            let forward = Self::parse(port).ok_or_else(|| {
                Error::new(format!(
                    "Invalid port '{port}'. Must be in the form of [local:][host:]port"
                ))
            })?;
            if !result.contains(&forward) {
                result.push(forward);
            }
        }
        Ok(result)
    }

    fn target(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// What `portsAttributes` has for the port, by its number, a range, or the host and port.
    fn attributes<'a>(&self, config: &'a Obj) -> Option<&'a Obj> {
        let is_local = self.host == "localhost";
        let matches = |key: &str| {
            let range = key.split_once('-').and_then(|(from, to)| {
                Some(from.trim().parse::<u16>().ok()?..=to.trim().parse::<u16>().ok()?)
            });
            is_local
                && (key.parse() == Ok(self.port) || range.is_some_and(|r| r.contains(&self.port)))
                || key == self.target()
        };
        let ports = config.get("portsAttributes").and_then(Value::as_object);
        let found = ports.and_then(|p| p.iter().find(|(key, _)| matches(key)));
        let found = found.map(|(_, attributes)| attributes);
        found
            .or_else(|| config.get("otherPortsAttributes"))
            .and_then(Value::as_object)
    }
}

/// Listens on the port at all addresses, 0 for any.
fn listen(addresses: &[IpAddr], port: u16, optional: bool) -> std::io::Result<Vec<TcpListener>> {
    let mut port = port;
    let mut listeners = Vec::new();
    for address in addresses {
        match TcpListener::bind(SocketAddr::new(*address, port)) {
            Ok(listener) => {
                port = listener.local_addr()?.port();
                listeners.push(listener);
            }
            // There might be no IPv6.
            Err(e) if optional && !is_unavailable(&e) && !listeners.is_empty() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(listeners)
}

fn is_unavailable(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::AddrInUse | ErrorKind::PermissionDenied)
}

/// Listens on the port or, unless it is required, on one of the next.
fn listen_near(
    addresses: &[IpAddr],
    optional: bool,
    port: u16,
    required: bool,
) -> std::io::Result<Vec<TcpListener>> {
    let first = listen(addresses, port, optional);
    match first {
        Err(ref e) if !required && is_unavailable(e) => {}
        first => return first,
    }
    let next = (port..=port.saturating_add(20)).skip(1);
    let next = next.filter(|p| *p >= 1024);
    let found = next
        .chain([0])
        .find_map(|p| listen(addresses, p, optional).ok());
    found.map_or(first, Ok)
}

/// The local part of `docker exec` for a connection.
struct Helper {
    client: Child,
    /// The process in the container.
    pid: Receiver<String>,
    messages: Arc<Mutex<String>>,
}

impl Helper {
    fn start(mut command: Command) -> std::io::Result<Self> {
        let mut client = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stderr = BufReader::new(client.stderr.take().expect("is piped"));
        let (sender, pid) = sync_channel(1);
        let messages = Arc::new(Mutex::new(String::new()));
        let output = messages.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = stderr.read_line(&mut line);
            if line.trim().parse::<u32>().is_ok() {
                let _ = sender.send(line.trim().to_owned());
            } else if let Ok(mut output) = output.lock() {
                output.push_str(&line);
            }
            let mut rest = Vec::new();
            let _ = stderr.read_to_end(&mut rest);
            if let Ok(mut output) = output.lock() {
                output.push_str(&String::from_utf8_lossy(&rest));
            }
        });
        Ok(Helper {
            client,
            pid,
            messages,
        })
    }

    /// Waits for the client to end by itself.
    fn ends_within(&mut self, time: Duration) -> bool {
        let end = Instant::now() + time;
        while matches!(self.client.try_wait(), Ok(None)) {
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

/// Runs the script in the container, with some started in advance as this takes a while.
struct Helpers {
    path: String,
    args: Vec<String>,
    container: String,
    ready: Mutex<Vec<Helper>>,
    log: Log,
}

impl Helpers {
    const READY: usize = 2;

    fn command(&self, options: &[&str], command: &[&str]) -> Command {
        let mut cmd = Command::new(&self.path);
        cmd.args(&self.args).arg("exec").args(options);
        cmd.arg(&self.container).args(command);
        cmd
    }

    fn start(&self) -> std::io::Result<Helper> {
        Helper::start(self.command(&["-i"], &["/bin/sh", "-c", SCRIPT]))
    }

    fn fill(&self) {
        while self.ready.lock().is_ok_and(|r| r.len() < Self::READY) {
            let Ok(helper) = self.start() else { return };
            if let Ok(mut ready) = self.ready.lock() {
                ready.insert(0, helper);
            }
        }
    }

    fn take(self: &Arc<Self>) -> std::io::Result<Helper> {
        let mut ready = None;
        while let Some(mut helper) = self.ready.lock().ok().and_then(|mut r| r.pop()) {
            if matches!(helper.client.try_wait(), Ok(None)) {
                ready = Some(helper);
                break;
            }
        }
        let helpers = self.clone();
        std::thread::spawn(move || helpers.fill());
        ready.map_or_else(|| self.start(), Ok)
    }

    /// Forwards a connection until one of the sides closes it.
    fn connect(self: &Arc<Self>, connection: &TcpStream, forward: &Forward) -> std::io::Result<()> {
        let _ = connection.set_nodelay(true);
        let mut helper = self.take()?;
        let mut stdin = helper.client.stdin.take().expect("is piped");
        let mut stdout = helper.client.stdout.take().expect("is piped");
        writeln!(stdin, "{} {}", forward.host, forward.port)?;

        let mut from = connection.try_clone()?;
        let mut to = connection.try_clone()?;
        // Ends when the script does, or when nothing can be sent anymore.
        let receiver = std::thread::spawn(move || {
            let result = copy(&mut stdout, &mut to);
            let _ = to.shutdown(Shutdown::Both);
            result
        });
        let sent = copy(&mut from, &mut stdin);
        drop(stdin);
        // Without an error, the other side can still answer.
        let received = if sent.is_ok() {
            receiver.join().ok()
        } else {
            None
        };
        let is_complete = matches!(received, Some(Ok(_)));
        if !(helper.ends_within(Duration::from_secs(if is_complete { 5 } else { 1 }))) {
            // `docker exec` does not end the process.
            if let Ok(pid) = helper.pid.recv_timeout(Duration::from_secs(1)) {
                let script = format!("kill -9 -- -{pid} 2>/dev/null || kill -9 {pid}");
                let _ = self.command(&[], &["/bin/sh", "-c", &script]).output();
            }
            let _ = helper.client.kill();
        }
        let _ = helper.client.wait();
        let _ = connection.shutdown(Shutdown::Both);
        let messages = helper.messages.lock().map(|m| m.trim().to_owned());
        if let Some(message) = messages.ok().filter(|m| !m.is_empty()) {
            self.log.write(&message, Level::Warning);
        }
        Ok(())
    }
}

fn copy(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<()> {
    let mut buffer = vec![0; 65536];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                to.write_all(&buffer[..n])?;
                to.flush()?;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn parse_addresses(addresses: &[String]) -> Result<Vec<IpAddr>> {
    let parse = |a: &String| {
        let a = if a == "localhost" { "127.0.0.1" } else { a };
        a.parse()
            .map_err(|_| Error::new(format!("Invalid address '{a}'. Must be an IP address")))
    };
    addresses.iter().map(parse).collect()
}

/// The configuration of the container, with later changes to the ports.
fn ports_config(merged: &Obj, config: &Obj) -> Obj {
    let mut result = Obj::new();
    let ports = [merged, config].map(|c| str_list(c.get("forwardPorts")));
    result.insert("forwardPorts".into(), ports.concat().into());
    let entries = [merged, config].map(|c| c.get("portsAttributes").and_then(Value::as_object));
    let entries: Obj =
        entries
            .into_iter()
            .rev()
            .flatten()
            .flatten()
            .fold(Obj::new(), |mut all, (key, value)| {
                all.entry(key.clone()).or_insert_with(|| value.clone());
                all
            });
    result.insert("portsAttributes".into(), entries.into());
    let key = "otherPortsAttributes";
    if let Some(others) = config.get(key).or_else(|| merged.get(key)) {
        result.insert(key.into(), others.clone());
    }
    result
}

/// Calls `ready` with the ports, and returns when the container has stopped.
pub fn port_forward(
    found: Found,
    ports: &[String],
    addresses: &[String],
    docker: &Docker,
    ready: impl FnOnce(&str, Vec<Value>),
) -> Result<()> {
    let details = found.container;
    let details = details.ok_or_else(|| Error::new("Dev container not found."))?;
    if details["State"]["Status"] != "running" {
        return Err(Error::new("Dev container is not running."));
    }
    let log = &docker.log;
    let labels = Some(&found.id_labels[..]);
    let metadata = Metadata::from_container(&details, &found.config, &[], labels, log)?;
    let merged = metadata::merge(&found.config.config, &metadata.config);
    let config = ports_config(&merged, &found.config.config);
    let forwards = if ports.is_empty() {
        Forward::parse_all(&str_list(config.get("forwardPorts")))?
    } else {
        Forward::parse_all(ports)?
    };
    if forwards.is_empty() {
        return Err(Error::new("There are no ports to forward. Set forwardPorts in devcontainer.json, or give them on the command line."));
    }

    let optional = addresses.is_empty();
    let addresses = if optional {
        vec![[127, 0, 0, 1].into(), std::net::Ipv6Addr::LOCALHOST.into()]
    } else {
        parse_addresses(addresses)?
    };
    let mut listeners = Vec::new();
    let mut results = Vec::new();
    for forward in forwards {
        let attributes = forward.attributes(&config);
        let get = |key: &str| attributes.and_then(|a| get_truthy(a, key));
        let port = forward.local.unwrap_or(forward.port);
        let required = forward.local.is_some() || get("requireLocalPort").is_some();
        let bound = listen_near(&addresses, optional, port, required)
            .map_err(|e| Error::new(format!("Cannot listen on port {port}: {e}")))?;
        let local = bound[0].local_addr()?;
        let mut address = local.ip().to_string();
        if local.ip().is_loopback() || local.ip().is_unspecified() {
            address = "localhost".into();
        } else if local.is_ipv6() {
            address = format!("[{address}]");
        }
        let mut shown = format!("{address}:{}", local.port());
        let mut result = json!({
            "localPort": local.port(), "host": forward.host, "port": forward.port
        });
        if let Some(label) = get("label") {
            result["label"] = label.clone();
        }
        let protocol = attributes.and_then(|a| get_str(a, "protocol"));
        if let Some(protocol @ ("http" | "https")) = protocol {
            shown = format!("{protocol}://{shown}");
            result["url"] = shown.clone().into();
        }
        let label = get("label").map_or(String::new(), |l| format!(" ({})", to_js_string(l)));
        let text = format!("Forwarding {shown} to {}{label}", forward.target());
        log.write(&text, Level::Info);
        listeners.push((forward, bound));
        results.push(result);
    }

    let helpers = Arc::new(Helpers {
        path: docker.path.clone(),
        args: docker.args.clone(),
        container: docker::id(&details).to_owned(),
        ready: Mutex::default(),
        log: log.clone(),
    });
    for (forward, bound) in listeners {
        for listener in bound {
            let (helpers, forward) = (helpers.clone(), forward.clone());
            std::thread::spawn(move || accept(&listener, &forward, &helpers));
        }
    }
    let filler = helpers.clone();
    std::thread::spawn(move || filler.fill());
    ready(docker::id(&details), results);
    docker.capture(&["wait", docker::id(&details)])?;
    Err(Error::new("The dev container has stopped."))
}

fn accept(listener: &TcpListener, forward: &Forward, helpers: &Arc<Helpers>) {
    loop {
        let Ok((connection, _)) = listener.accept() else {
            // For example too many open files.
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let (forward, helpers) = (forward.clone(), helpers.clone());
        std::thread::spawn(move || {
            let text = format!("Connection to {}", forward.target());
            let started = helpers.log.start(&text, Level::Debug);
            if let Err(e) = helpers.connect(&connection, &forward) {
                helpers
                    .log
                    .write(&format!("{text} failed: {e}"), Level::Warning);
            }
            helpers.log.stop(&text, started, Level::Debug);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forward(local: Option<u16>, host: &str, port: u16) -> Option<Forward> {
        Some(Forward {
            local,
            host: host.into(),
            port,
        })
    }

    #[test]
    fn parses_ports() {
        let parse = Forward::parse;
        assert_eq!(parse("3000"), forward(None, "localhost", 3000));
        assert_eq!(parse("80:3000"), forward(Some(80), "localhost", 3000));
        assert_eq!(parse("db:5432"), forward(None, "db", 5432));
        assert_eq!(parse("0:db:5432"), forward(Some(0), "db", 5432));
        assert_eq!(parse("127.0.0.1:1"), forward(None, "localhost", 1));
        for invalid in [
            "", "0", "a", "70000", "x:db:1", "-a:1", "a b:1", "1:2:3:4", ":1",
        ] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn finds_attributes() {
        let config = json!({
            "portsAttributes": {
                "3000": {"label": "a"}, "4000-4010": {"label": "b"}, "db:3000": {"label": "c"}
            },
            "otherPortsAttributes": {"label": "d"}
        });
        let label = |port: &str| {
            let forward = Forward::parse(port).unwrap();
            let attributes = forward.attributes(config.as_object().unwrap());
            get_str(attributes.unwrap(), "label").unwrap().to_owned()
        };
        let labels = ["3000", "4005", "db:3000", "4011", "db:4000"].map(label);
        assert_eq!(labels, ["a", "b", "c", "d", "d"]);
    }

    #[test]
    fn uses_changed_configuration() {
        let merged =
            json!({"forwardPorts": [1, "db:2"], "portsAttributes": {"1": {"label": "a"}, "2": {}}});
        let config = json!({"forwardPorts": [1, 3], "portsAttributes": {"1": {"label": "b"}}});
        let [merged, config] = [merged, config].map(|c| c.as_object().unwrap().clone());
        let result = ports_config(&merged, &config);
        let ports = Forward::parse_all(&str_list(result.get("forwardPorts"))).unwrap();
        let ports: Vec<_> = ports.iter().map(Forward::target).collect();
        assert_eq!(ports, ["localhost:1", "db:2", "localhost:3"]);
        assert_eq!(
            result["portsAttributes"],
            json!({"1": {"label": "b"}, "2": {}})
        );
    }

    #[test]
    fn takes_another_port() {
        let addresses = [[127, 0, 0, 1].into()];
        let taken = listen(&addresses, 0, true).unwrap();
        let port = taken[0].local_addr().unwrap().port();
        assert!(listen_near(&addresses, true, port, true).is_err());
        let other = listen_near(&addresses, true, port, false).unwrap();
        assert_ne!(other[0].local_addr().unwrap().port(), port);
    }
}
