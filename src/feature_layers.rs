//! The files that install Features in an image build, ported from upstream's
//! `containerFeaturesConfiguration.ts` and `containerFeatures.ts`.

use crate::build::Secret;
use crate::features::{FeatureSet, Source};
use crate::js::{get_str, get_truthy, to_js_string, truthy, Obj};
use crate::shell::passwd_command;
use serde_json::Value;

/// Where Features are in the container while they are installed.
const TARGET: &str = "/tmp/dev-container-features";
pub const BUILTIN_ENV: &str = "devcontainer-features.builtin.env";
pub const ENV: &str = "devcontainer-features.env";
pub const INSTALL_SCRIPT: &str = "devcontainer-features-install.sh";
/// The image with the Features for builds without BuildKit's build contexts.
pub const CONTENT_IMAGE: &str = "dev_container_feature_content_temp";
const CONTENT_STAGE: &str = "dev_containers_feature_content_source";

pub struct Layers<'a> {
    pub features: &'a [FeatureSet],
    pub container_user: &'a str,
    pub remote_user: &'a str,
    /// Whether the Features are in a build context, not in an image.
    pub use_build_context: bool,
    /// The image with the Features if they are not in a build context.
    pub content_image: &'a str,
    /// Available to the install scripts in /run/secrets.
    pub secrets: &'a [Secret],
    /// The `LABEL` instruction with the metadata.
    pub label: &'a str,
    pub container_env: Option<&'a Obj>,
}

impl Layers<'_> {
    /// The stages to add to a Dockerfile.
    pub fn dockerfile(&self) -> String {
        let content_stage = if self.use_build_context {
            String::new()
        } else {
            format!("FROM {} as {CONTENT_STAGE}", self.content_image)
        };
        let builtin_env = self.source(BUILTIN_ENV);
        let layers = self.layers();
        let mut v1_env = String::new();
        for set in self.features.iter().filter(|f| !is_v2(f)) {
            v1_env.push('\n');
            if truthy(set.value()) {
                v1_env += &container_env(object(&set.feature, "containerEnv"), false);
            }
        }
        let label = self.label;
        let env = container_env(self.container_env, true);
        format!(
            "

{content_stage}

ARG _DEV_CONTAINERS_BASE_IMAGE=scratch

FROM $_DEV_CONTAINERS_BASE_IMAGE AS dev_containers_feature_content_normalize
USER root
COPY --from={CONTENT_STAGE} {builtin_env} /tmp/build-features/
RUN chmod -R 0755 /tmp/build-features/

FROM $_DEV_CONTAINERS_BASE_IMAGE AS dev_containers_target_stage

USER root

RUN mkdir -p {TARGET}
COPY --from=dev_containers_feature_content_normalize /tmp/build-features/ {TARGET}

{layers}

{v1_env}

ARG _DEV_CONTAINERS_IMAGE_USER=root
USER $_DEV_CONTAINERS_IMAGE_USER

{label}

{env}
"
        )
    }

    fn source(&self, path: &str) -> String {
        if self.use_build_context {
            path.to_owned()
        } else {
            format!("/tmp/build-features/{path}")
        }
    }

    fn layers(&self) -> String {
        let home = |name: &str, user: &str| {
            let command = passwd_command(user);
            format!("echo \"{name}=$({command} | cut -d: -f6)\" >> {TARGET}/{BUILTIN_ENV}")
        };
        let mut result = format!(
            "RUN \\\n{} && \\\n{}\n\n",
            home("_CONTAINER_USER_HOME", self.container_user),
            home("_REMOTE_USER_HOME", self.remote_user)
        );
        let (v2, v1): (Vec<_>, Vec<_>) = self.features.iter().partition(|f| is_v2(f));
        for set in v1 {
            result += &self.install(set, "install.sh");
        }
        for set in v2 {
            result += &container_env(object(&set.feature, "containerEnv"), false);
            result += "\n";
            result += &self.install(set, INSTALL_SCRIPT);
        }
        result
    }

    fn install(&self, set: &FeatureSet, script: &str) -> String {
        let id = get_str(&set.feature, "consecutiveId").unwrap_or("");
        let (source, target) = (self.source(id), format!("{TARGET}/{id}"));
        let secrets = self.secrets.iter();
        let secrets: String = secrets
            .flat_map(|s| ["--mount=type=secret,id=", &s.id, " "])
            .collect();
        if !self.use_build_context {
            return format!(
                "COPY --chown=root:root --from={CONTENT_STAGE} {source} {target}
RUN {secrets}chmod -R 0755 {target} \\
&& cd {target} \\
&& chmod +x ./{script} \\
&& ./{script}

"
            );
        }
        let mounted = format!("/tmp/build-features-src/{id}");
        format!(
            "RUN {secrets}--mount=type=bind,from={CONTENT_STAGE},source={source},target={mounted} \\
    cp -ar {mounted} {TARGET} \\
 && chmod -R 0755 {target} \\
 && cd {target} \\
 && chmod +x ./{script} \\
 && ./{script} \\
 && rm -rf {target}

"
        )
    }
}

fn is_v2(set: &FeatureSet) -> bool {
    set.internal_version == Some("2")
}

fn object<'a>(o: &'a Obj, key: &str) -> Option<&'a Obj> {
    o.get(key).and_then(Value::as_object)
}

/// `ENV` instructions.
fn container_env(env: Option<&Obj>, escape_dollar: bool) -> String {
    let instruction = |(name, value): (&String, &Value)| {
        let mut escaped = String::new();
        for c in to_js_string(value).chars() {
            if matches!(c, '"' | '\\') || escape_dollar && c == '$' {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        format!("ENV {name}=\"{escaped}\"")
    };
    let instructions: Vec<_> = env.into_iter().flatten().map(instruction).collect();
    instructions.join("\n")
}

/// Turns an ID into the name of an environment variable.
pub fn safe_id(id: &str) -> String {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let id: String = id
        .encode_utf16()
        .map(|unit| {
            let c = char::from_u32(unit.into()).filter(|c| is_word(*c));
            c.unwrap_or('_')
        })
        .collect();
    let rest = id.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    let prefix = if rest.len() < id.len() { "_" } else { "" };
    format!("{prefix}{rest}").to_uppercase()
}

/// The value of the option that a string sets.
fn main_value(feature: &Obj) -> Option<Value> {
    let value = feature.get("value").unwrap_or(&Value::Null);
    let options = object(feature, "options");
    let Some(version) = options.and_then(|o| get_truthy(o, "version")) else {
        return Some(truthy(value).into());
    };
    match value {
        Value::Object(o) => o.get("version").or(version.get("default")).cloned(),
        _ => Some(value.clone()),
    }
}

/// The options with their defaults.
fn option_values(feature: &Obj) -> Obj {
    let options = object(feature, "options");
    let mut values = Obj::new();
    for (name, option) in options.into_iter().flatten() {
        if let Some(default) = option.get("default") {
            values.insert(name.clone(), default.clone());
        }
    }
    match feature.get("value") {
        Some(Value::Object(o)) => values.extend(o.clone()),
        Some(value) if options.is_some_and(|o| get_truthy(o, "version").is_some()) => {
            values.insert("version".into(), value.clone());
        }
        _ => {}
    }
    values
}

/// The variables with the options, as lines for a shell.
fn variables(set: &FeatureSet) -> Vec<String> {
    let prefix = if is_v2(set) {
        String::new()
    } else {
        format!("_BUILD_ARG_{}", safe_id(set.id()))
    };
    let values = option_values(&set.feature);
    let mut lines: Vec<_> = values
        .iter()
        .map(|(name, value)| {
            let separator = if prefix.is_empty() { "" } else { "_" };
            let (name, value) = (safe_id(name), to_js_string(value));
            format!("{prefix}{separator}{name}=\"{value}\"")
        })
        .collect();
    if !prefix.is_empty() {
        lines.push(format!("{prefix}=true"));
    }
    if let Some(name) = get_truthy(&set.feature, "buildArg") {
        let value = main_value(&set.feature).as_ref().map(to_js_string);
        let value = value.unwrap_or_else(|| "undefined".into());
        lines.push(format!("{}={value}", to_js_string(name)));
    }
    lines
}

/// The files to add to the folder of a Feature: names and contents.
pub fn files(set: &FeatureSet) -> Vec<(&'static str, String)> {
    let mut lines = variables(set);
    if is_v2(set) {
        let script = install_script(set, &lines);
        return vec![(ENV, lines.join("\n")), (INSTALL_SCRIPT, script)];
    }
    if !truthy(set.value()) {
        return vec![(ENV, String::new())];
    }
    lines.push(format!(
        "_BUILD_ARG_{}_TARGETPATH=/usr/local/devcontainer-features/{}",
        safe_id(set.id()),
        get_str(&set.feature, "consecutiveId").unwrap_or("")
    ));
    vec![(ENV, lines.join("\n"))]
}

fn install_script(set: &FeatureSet, variables: &[String]) -> String {
    // Everything is in single quotes.
    let escape = |text: &str| text.replace('\'', "'\\''");
    let feature = &set.feature;
    let get = |key: &str, default: &str| match feature.get(key) {
        None | Some(Value::Null) => default.to_owned(),
        Some(value) => escape(&to_js_string(value)),
    };
    let id = match set.source {
        Source::Oci { .. } | Source::GitHub { .. } => escape(set.user_id_without_version()),
        _ => "Unknown".into(),
    };
    let (name, description) = (get("name", "Unknown"), get("description", ""));
    let (version, documentation) = (get("version", ""), get("documentationURL", ""));
    let options: Vec<_> = variables.iter().map(|v| format!("    {v}")).collect();
    let options = escape(&options.join("\n"));

    let mut warning = String::new();
    if get_truthy(feature, "deprecated").is_some() {
        warning += &format!("(!) WARNING: Using the deprecated Feature \"{}\". This Feature will no longer receive any further updates/support.\n", escape(set.id()));
    }
    let legacy_ids = feature.get("legacyIds").and_then(Value::as_array);
    let current_id = get_str(feature, "currentId").filter(|id| *id != set.id());
    if let (Some(_), Some(id)) = (legacy_ids.filter(|ids| !ids.is_empty()), current_id) {
        warning += &format!("(!) WARNING: This feature has been renamed. Please update the reference in devcontainer.json to \"{}\".", escape(id));
    }
    if !warning.is_empty() {
        warning = format!("echo '{warning}'");
    }
    let help = if documentation.is_empty() {
        String::new()
    } else {
        format!(
            " Look at the documentation at {documentation} for help troubleshooting this error."
        )
    };
    format!(
        "#!/bin/sh
set -e

on_exit () {{
	[ $? -eq 0 ] && exit
	echo 'ERROR: Feature \"{name}\" ({id}) failed to install!{help}'
}}

trap on_exit EXIT

echo ===========================================================================
{warning}
echo 'Feature       : {name}'
echo 'Description   : {description}'
echo 'Id            : {id}'
echo 'Version       : {version}'
echo 'Documentation : {documentation}'
echo 'Options       :'
echo '{options}'
echo ===========================================================================

set -a
. ../{BUILTIN_ENV}
. ./{ENV}
set +a

chmod +x ./install.sh
./install.sh
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Obj {
        v.as_object().unwrap().clone()
    }

    // Cases from upstream's featureHelpers.test.ts and generateFeaturesConfig.test.ts.
    #[test]
    fn safe_ids() {
        for (id, expected) in [
            ("option1", "OPTION1"),
            ("a-name", "A_NAME"),
            ("1name", "_NAME"),
            ("12345_option-name", "_OPTION_NAME"),
            ("__a", "_A"),
            ("a.b/ü", "A_B__"),
        ] {
            assert_eq!(safe_id(id), expected);
        }
    }

    #[test]
    fn values_of_options() {
        let options = json!({"version": {"default": "latest"}, "x": {"default": true}, "y": {}});
        let values = |value| option_values(&obj(json!({"options": options, "value": value})));
        assert_eq!(values(json!("1")), obj(json!({"version": "1", "x": true})));
        assert_eq!(
            values(json!({"y": "a"})),
            obj(json!({"version": "latest", "x": true, "y": "a"}))
        );
        let main = |feature| main_value(&obj(feature));
        assert_eq!(
            main(json!({"options": options, "value": {}})),
            Some(json!("latest"))
        );
        assert_eq!(main(json!({"value": "1"})), Some(json!(true)));
    }

    #[test]
    fn env_instructions() {
        let env = obj(json!({"A": "x \"y\" \\", "PATH": "/a:${PATH}"}));
        let expected = "ENV A=\"x \\\"y\\\" \\\\\"\nENV PATH=\"/a:${PATH}\"";
        assert_eq!(container_env(Some(&env), false), expected);
        assert!(container_env(Some(&env), true).ends_with("/a:\\${PATH}\""));
        assert_eq!(container_env(None, true), "");
    }
}
