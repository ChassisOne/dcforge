use crate::js::Obj;
use std::fmt;

/// An error with the fields the upstream CLI reports in its JSON result and exit code.
#[derive(Debug, Clone, Default)]
pub struct Error {
    pub message: String,
    /// Set for errors with a user-facing description (upstream's `ContainerError`).
    pub description: Option<String>,
    pub container_id: Option<String>,
    /// More entries for the result.
    pub data: Option<Box<Obj>>,
    /// Exit code of a failed command.
    pub code: Option<i32>,
    /// Signal that ended a failed command.
    pub signal: Option<i32>,
    /// Output of a failed command.
    pub output: String,
    /// Whether the output is in the log already.
    pub output_shown: bool,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            ..Default::default()
        }
    }

    pub fn described(description: impl Into<String>) -> Self {
        let description = description.into();
        Error {
            message: description.clone(),
            description: Some(description),
            ..Default::default()
        }
    }

    pub fn unsupported(what: &str) -> Self {
        Error::described(format!("{what} are not supported yet by {}.", crate::NAME))
    }

    /// For a file that can't be read, with Node.js' message if it does not exist.
    pub fn open(e: &std::io::Error, path: &str) -> Self {
        Error::new(match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("ENOENT: no such file or directory, open '{path}'")
            }
            _ => format!("{e}, open '{path}'"),
        })
    }

    /// Wraps the original error, keeping its message.
    pub fn describe(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::new(e.to_string())
    }
}
