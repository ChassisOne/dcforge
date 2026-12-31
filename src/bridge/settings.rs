//! The files in `config_dir()`. Several processes can change them.

use crate::error::{Error, Result};
use crate::paths;
use serde_json::Value;
use std::fs::File;
use std::os::fd::AsRawFd;

const VERSION: u64 = 1;

/// None if there is no such file.
pub fn read(path: &str) -> Result<Option<Value>> {
    let text = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        text => text.map_err(|e| Error::open(&e, path))?,
    };
    let error = |why: &str| Error::described(format!("'{path}' can't be used: {why}"));
    let value: Value = serde_json::from_str(&text).map_err(|e| error(&e.to_string()))?;
    if value["version"].as_u64() != Some(VERSION) {
        return Err(error("It is from another version of dcforge."));
    }
    Ok(Some(value))
}

/// Writes an object with one entry besides the version.
pub fn write(path: &str, name: &str, value: impl Into<Value>) -> Result<()> {
    let mut content = serde_json::Map::new();
    content.insert("version".into(), VERSION.into());
    content.insert(name.into(), value.into());
    replace(path, &format!("{:#}\n", Value::Object(content)))
}

/// Others see the old or the new content.
pub fn replace(path: &str, text: &str) -> Result<()> {
    let new = format!("{path}.new");
    paths::write_new(new.as_ref(), text.as_bytes(), 0o600)?;
    std::fs::rename(&new, path).map_err(|e| Error::open(&e, path))
}

/// Waits for other processes that change the file. The lock ends with the result.
pub fn lock(path: &str) -> Result<File> {
    let path = format!("{path}.lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    let file = options.open(&path).map_err(|e| Error::open(&e, &path))?;
    // SAFETY: The file is open.
    while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e.into());
        }
    }
    Ok(file)
}
