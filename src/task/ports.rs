//! The ports of a task: published on random ones of 127.0.0.1, so that tasks don't conflict.

use crate::compose::SERVICE_LABEL;
use crate::js::to_js_string;
use serde_json::{json, Value};

/// The value for `-p` that publishes the same port of the container.
pub fn local_publish(spec: &str) -> String {
    let field = |name: &str| spec.split(',').find_map(|f| f.trim().strip_prefix(name));
    if let Some(target) = field("target=") {
        let protocol = field("protocol=").map_or(String::new(), |p| format!("/{p}"));
        return format!("127.0.0.1::{target}{protocol}");
    }
    let port = spec.rsplit(':').next().unwrap_or(spec);
    format!("127.0.0.1::{port}")
}

/// The values for `-p` from `appPort`.
pub fn rewrite_app_ports(app_port: Option<&Value>) -> Vec<String> {
    let ports = match app_port {
        Some(Value::Array(ports)) => ports.as_slice(),
        Some(port @ (Value::Number(_) | Value::String(_))) => std::slice::from_ref(port),
        _ => &[],
    };
    ports
        .iter()
        .map(|p| local_publish(&to_js_string(p)))
        .collect()
}

/// The arguments for `docker run` with other values for `-p` and `--publish`.
pub fn rewrite_run_args(run_args: &[String]) -> Vec<String> {
    let mut is_value = false;
    let rewrite = |arg: &String| {
        if std::mem::take(&mut is_value) {
            return local_publish(arg);
        }
        if arg == "-p" || arg == "--publish" {
            is_value = true;
            return arg.clone();
        }
        for option in ["--publish=", "-p=", "-p"] {
            if let Some(value) = arg.strip_prefix(option) {
                return format!("{option}{}", local_publish(value));
            }
        }
        arg.clone()
    };
    run_args.iter().map(rewrite).collect()
}

/// Where a port of a container is on this computer.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PortMapping {
    /// The service of Docker Compose.
    pub service: Option<String>,
    pub container_port: u16,
    pub protocol: String,
    pub host_ip: String,
    pub host_port: u16,
}

impl std::fmt::Display for PortMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if let Some(service) = &self.service {
            write!(f, "{service}:")?;
        }
        write!(f, "{}", self.container_port)?;
        if self.protocol != "tcp" {
            write!(f, "/{}", self.protocol)?;
        }
        write!(f, "->{}:{}", self.host_ip, self.host_port)
    }
}

/// The published ports of running containers.
pub fn mappings(containers: &[Value]) -> Vec<PortMapping> {
    let mut found = Vec::new();
    for container in containers {
        let service = container["Config"]["Labels"][SERVICE_LABEL].as_str();
        let ports = container["NetworkSettings"]["Ports"].as_object();
        for (port, bindings) in ports.into_iter().flatten() {
            let (port, protocol) = port.split_once('/').unwrap_or((port, "tcp"));
            for binding in bindings.as_array().into_iter().flatten() {
                let host_port = binding["HostPort"].as_str().and_then(|p| p.parse().ok());
                let (Ok(container_port), Some(host_port)) = (port.parse(), host_port) else {
                    continue;
                };
                found.push(PortMapping {
                    service: service.map(str::to_owned),
                    container_port,
                    protocol: protocol.to_owned(),
                    host_ip: binding["HostIp"].as_str().unwrap_or("").to_owned(),
                    host_port,
                });
            }
        }
    }
    found.sort();
    found
}

pub fn to_json(mappings: &[PortMapping]) -> Value {
    let to_json = |m: &PortMapping| {
        let mut value = json!({});
        if let Some(service) = &m.service {
            value["service"] = service.as_str().into();
        }
        value["containerPort"] = m.container_port.into();
        value["protocol"] = m.protocol.as_str().into();
        value["hostIp"] = m.host_ip.as_str().into();
        value["hostPort"] = m.host_port.into();
        value
    };
    mappings.iter().map(to_json).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn publishes_locally() {
        for (from, to) in [
            ("80", "127.0.0.1::80"),
            ("8080:80", "127.0.0.1::80"),
            ("0.0.0.0:8080:80/udp", "127.0.0.1::80/udp"),
            ("127.0.0.1:9000:9000", "127.0.0.1::9000"),
            ("8000-8001:8000-8001", "127.0.0.1::8000-8001"),
            ("[::1]:8080:80", "127.0.0.1::80"),
        ] {
            assert_eq!(local_publish(from), to);
        }
    }

    #[test]
    fn rewrites_run_args() {
        let from = [
            "-p",
            "9000:9000",
            "--publish=5000:5000/udp",
            "-p8080:80",
            "-P",
            "--label",
            "a=b",
            "--publish",
            "1:2",
            "-p=3:4",
            "-p",
        ];
        let to = [
            "-p",
            "127.0.0.1::9000",
            "--publish=127.0.0.1::5000/udp",
            "-p127.0.0.1::80",
            "-P",
            "--label",
            "a=b",
            "--publish",
            "127.0.0.1::2",
            "-p=127.0.0.1::4",
            "-p",
        ];
        assert_eq!(rewrite_run_args(&args(&from)), args(&to));
        // With all fields, where only the port in the container is kept.
        let long = "published=8080,target=80,protocol=udp";
        assert_eq!(local_publish(long), "127.0.0.1::80/udp");
    }

    #[test]
    fn app_ports() {
        let rewrite = |ports: Value| rewrite_app_ports(Some(&ports));
        assert_eq!(
            rewrite(json!([8080, "3000:3000"])),
            ["127.0.0.1::8080", "127.0.0.1::3000"]
        );
        assert_eq!(rewrite(json!(8080)), ["127.0.0.1::8080"]);
        assert_eq!(rewrite_app_ports(None), args(&[]));
    }

    #[test]
    fn reads_mappings() {
        let container = |service: Value, ports: Value| json!({"Config": {"Labels": service}, "NetworkSettings": {"Ports": ports}});
        let binding = |ip: &str, port: &str| json!({"HostIp": ip, "HostPort": port});
        let db = container(
            json!({"com.docker.compose.service": "db"}),
            json!({"5432/tcp": [binding("127.0.0.1", "49153")], "9/tcp": null}),
        );
        let app = container(
            json!({}),
            json!({"53/udp": [binding("127.0.0.1", "49154")]}),
        );
        let found = mappings(&[db, app, json!({})]);
        let mapping =
            |service: Option<&str>, container_port, protocol: &str, host_port| PortMapping {
                service: service.map(str::to_owned),
                container_port,
                protocol: protocol.into(),
                host_ip: "127.0.0.1".into(),
                host_port,
            };
        let expected = [
            mapping(None, 53, "udp", 49154),
            mapping(Some("db"), 5432, "tcp", 49153),
        ];
        assert_eq!(found, expected);
        assert_eq!(
            to_json(&found),
            json!([
                {"containerPort": 53, "protocol": "udp", "hostIp": "127.0.0.1", "hostPort": 49154},
                {"service": "db", "containerPort": 5432, "protocol": "tcp", "hostIp": "127.0.0.1", "hostPort": 49153},
            ])
        );
    }
}
