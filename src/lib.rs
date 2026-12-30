//! dcforge: a Rust implementation of the Dev Containers CLI.
//!
//! Large parts are ported from <https://github.com/devcontainers/cli>, see THIRD_PARTY_NOTICES.md.

mod archive;
mod build;
pub mod cli;
mod collection;
mod completion;
mod compose;
mod config;
mod container;
mod control_manifest;
mod docker;
mod dockerfile;
mod error;
mod exec;
mod feature_commands;
mod feature_layers;
mod feature_order;
mod feature_test;
mod features;
mod hint;
mod http;
mod js;
mod jsonc;
mod lifecycle;
mod lockfile;
mod log;
mod metadata;
mod oci;
mod oci_auth;
mod options;
mod paths;
mod port_forward;
mod process;
mod read_configuration;
mod semver;
mod shell;
mod shell_quote;
mod stop;
mod subst;
#[allow(dead_code)] // Used by the next commits.
mod task;
mod templates;
mod up;
mod user_commands;
mod worktree;
mod yaml;

/// The project's name for messages.
pub const NAME: &str = env!("CARGO_PKG_NAME");
/// The version of the upstream CLI this is compatible with, also reported by `--version`.
pub const UPSTREAM_VERSION: &str = "0.93.0";
