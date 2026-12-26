//! Variable substitution, ported from upstream's `variableSubstitution.ts`.

use crate::error::{Error, Result};
use crate::js::{stringify, Obj};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Default)]
pub struct Context {
    pub local_workspace_folder: Option<String>,
    pub container_workspace_folder: Option<String>,
    pub config_file: Option<String>,
    /// The id labels, once known.
    pub id_labels: Option<Vec<String>>,
    /// The container's environment, once known.
    pub container_env: Option<Obj>,
}

impl Context {
    /// Resolves the container workspace folder, which can itself use variables.
    pub fn resolve_container_folder(mut self) -> Result<Self> {
        if let Some(folder) = self
            .container_workspace_folder
            .clone()
            .filter(|f| !f.is_empty())
        {
            self.container_workspace_folder = Some(self.resolve(&folder)?);
        }
        Ok(self)
    }

    pub fn apply(&self, value: &Value) -> Result<Value> {
        Ok(match value {
            Value::String(s) => Value::String(self.resolve(s)?),
            Value::Array(a) => {
                Value::Array(a.iter().map(|v| self.apply(v)).collect::<Result<_>>()?)
            }
            Value::Object(o) if !is_uri(o) => Value::Object(self.apply_obj(o)?),
            other => other.clone(),
        })
    }

    pub fn apply_obj(&self, o: &Obj) -> Result<Obj> {
        o.iter()
            .map(|(k, v)| Ok((k.clone(), self.apply(v)?)))
            .collect()
    }

    fn resolve(&self, text: &str) -> Result<String> {
        // Upstream substitutes in up to three passes, so a value can bring in variables of a later one.
        let mut text = replace(text, |m, name, args| self.local(m, name, args))?;
        if self.id_labels.is_some() {
            text = replace(&text, |_, name, _| {
                Ok(match (&self.id_labels, name) {
                    (Some(labels), "devcontainerId") => Some(devcontainer_id(labels)),
                    _ => None,
                })
            })?;
        }
        if let Some(env) = &self.container_env {
            text = replace(&text, |m, name, args| {
                if name != "containerEnv" {
                    return Ok(None);
                }
                let get = |k: &str| env.get(k).and_then(Value::as_str).map(str::to_owned);
                self.lookup(get, m, args).map(Some)
            })?;
        }
        Ok(text)
    }

    fn local(&self, m: &str, name: &str, args: &[&str]) -> Result<Option<String>> {
        let local = self.local_workspace_folder.as_deref();
        let container = self.container_workspace_folder.as_deref();
        Ok(match name {
            "env" | "localEnv" => {
                let get = |k: &str| {
                    // `var_os` panics on names that can't exist.
                    let valid = !k.is_empty() && !k.contains(['=', '\0']);
                    valid
                        .then(|| std::env::var_os(k))
                        .flatten()
                        .map(|v| v.to_string_lossy().into())
                };
                Some(self.lookup(get, m, args)?)
            }
            "localWorkspaceFolder" => local.map(str::to_owned),
            "localWorkspaceFolderBasename" => local.map(crate::paths::basename).map(str::to_owned),
            "containerWorkspaceFolder" => container.map(str::to_owned),
            "containerWorkspaceFolderBasename" => {
                container.map(crate::paths::basename).map(str::to_owned)
            }
            _ => None,
        })
    }

    fn lookup(
        &self,
        get: impl Fn(&str) -> Option<String>,
        m: &str,
        args: &[&str],
    ) -> Result<String> {
        match args {
            [] => {
                let file = self.config_file.as_deref().map(crate::paths::basename);
                let file = file.map(|f| format!(" in {f}")).unwrap_or_default();
                Err(Error::described(format!(
                    "'{m}'{file} can not be resolved because no environment variable name is given."
                )))
            }
            [name, rest @ ..] => {
                Ok(get(name).unwrap_or_else(|| rest.first().copied().unwrap_or("").to_owned()))
            }
        }
    }
}

/// The serialized form of the `configFilePath` URI, which is not substituted.
fn is_uri(o: &Obj) -> bool {
    o.contains_key("$mid")
}

/// Replaces `${name:arg...}`; variables without a replacement are kept.
fn replace(
    text: &str,
    f: impl Fn(&str, &str, &[&str]) -> Result<Option<String>>,
) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find(['}', '\n', '\r', '\u{2028}', '\u{2029}']);
        match end.filter(|&e| tail.as_bytes()[e] == b'}') {
            Some(end) => {
                let m = &tail[..=end];
                let mut parts = tail[2..end].split(':');
                let name = parts.next().unwrap_or("");
                let args: Vec<_> = parts.collect();
                match f(m, name, &args)? {
                    Some(value) => out.push_str(&value),
                    None => out.push_str(m),
                }
                rest = &tail[end + 1..];
            }
            None => {
                out.push_str("${");
                rest = &tail[2..];
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// `name=value` pairs to an object; entries without `=` are ignored.
pub fn env_list_to_obj<S: AsRef<str>>(list: impl IntoIterator<Item = S>) -> Obj {
    list.into_iter()
        .filter_map(|e| {
            let (k, v) = e.as_ref().split_once('=')?;
            Some((k.to_owned(), Value::from(v)))
        })
        .collect()
}

/// The base-32 SHA-256 of the sorted labels.
fn devcontainer_id(labels: &[String]) -> String {
    let mut entries: Vec<_> = env_list_to_obj(labels).into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    let json = stringify(&Value::Object(entries.into_iter().collect()));
    let hash = Sha256::digest(json.as_bytes());
    // 52 digits of 5 bits: 256 bits with 4 leading zeros.
    (0..52)
        .map(|digit| {
            let value = (0..5).fold(0u32, |acc, i| {
                let bit = digit * 5 + i - 4;
                let set = bit >= 0 && hash[bit as usize / 8] >> (7 - bit % 8) & 1 == 1;
                acc << 1 | u32::from(set)
            });
            char::from_digit(value, 32).unwrap()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn context() -> Context {
        Context {
            local_workspace_folder: Some("/home/me/proj".into()),
            container_workspace_folder: Some("/ws/${localWorkspaceFolderBasename}".into()),
            config_file: Some("/home/me/proj/.devcontainer/devcontainer.json".into()),
            ..Default::default()
        }
        .resolve_container_folder()
        .unwrap()
    }

    #[test]
    fn substitutes_folders() {
        let v = json!({"a": ["${localWorkspaceFolder}/x", "${containerWorkspaceFolder}"], "n": 1,
            "b": "${localWorkspaceFolderBasename}-${containerWorkspaceFolderBasename}-${other}"});
        assert_eq!(
            context().apply(&v).unwrap(),
            json!({"a": ["/home/me/proj/x", "/ws/proj"], "n": 1, "b": "proj-proj-${other}"})
        );
    }

    #[test]
    fn local_env_defaults() {
        let r = |s: &str| context().resolve(s).unwrap();
        assert_eq!(r("${localEnv:DEVC_TEST_UNSET}"), "");
        assert_eq!(r("${localEnv:DEVC_TEST_UNSET:dflt}"), "dflt");
        assert_eq!(r("${localEnv:DEVC_TEST_UNSET:http://x}"), "http");
        assert_eq!(r("${env:PATH}"), std::env::var("PATH").unwrap());
        assert_eq!(r("${unclosed"), "${unclosed");
    }

    #[test]
    fn missing_variable_name() {
        assert_eq!(
            context().resolve("a ${localEnv}").unwrap_err().message,
            "'${localEnv}' in devcontainer.json can not be resolved because no environment variable name is given."
        );
    }

    #[test]
    fn container_env_is_kept_until_known() {
        let mut c = context();
        assert_eq!(c.resolve("${containerEnv:A}").unwrap(), "${containerEnv:A}");
        c.container_env = Some(env_list_to_obj(["A=b=c"]));
        assert_eq!(
            c.resolve("${containerEnv:A}|${containerEnv:B:d}").unwrap(),
            "b=c|d"
        );
    }

    #[test]
    fn devcontainer_id_matches_upstream() {
        // Computed with upstream's `beforeContainerSubstitute`.
        let id = devcontainer_id(&[
            "devcontainer.local_folder=/home/me/project".into(),
            "devcontainer.config_file=/home/me/project/.devcontainer/devcontainer.json".into(),
        ]);
        assert_eq!(id, "0e2es6og3jdg1b2jsrd207bkmrel58lonuoltdmegr184l4o50mg");
    }
}
