//! Runs the commands of coding agents in the environments of tasks.

use crate::error::{Error, Result};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

/// The folder for what is only needed while something runs. Sandboxes of agents can write to it, so
/// nothing in it decides what is allowed. Not in `TMPDIR`, which sandboxes change.
pub fn run_dir() -> Result<String> {
    let given = std::env::var("DCFORGE_RUN_DIR").ok();
    // SAFETY: Always succeeds.
    let user = unsafe { libc::geteuid() };
    let given = given.filter(|path| path.starts_with('/'));
    let path = given.unwrap_or_else(|| format!("/tmp/dcforge-{user}"));
    own_folder(&path)?;
    Ok(path)
}

/// Creates a folder that only we can use. All users can create folders in `/tmp`.
fn own_folder(path: &str) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        result => return Ok(result?),
    }
    let info = std::fs::symlink_metadata(path)?;
    // SAFETY: Always succeeds.
    let user = unsafe { libc::geteuid() };
    if info.is_dir() && info.uid() == user && info.permissions().mode() & 0o077 == 0 {
        return Ok(());
    }
    Err(Error::described(format!("'{path}' is not a folder that only you can use. Remove it, or set DCFORGE_RUN_DIR to another folder.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;

    #[test]
    fn run_dir_refuses_foreign_folder() {
        let folder = BuildFolder::create().unwrap();
        let path = |name: &str| folder.0.join(name).to_str().unwrap().to_owned();
        let new = path("new");
        for _ in 0..2 {
            own_folder(&new).unwrap();
        }
        let mode = std::fs::metadata(&new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::os::unix::fs::symlink(&new, path("link")).unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(path("file"), "").unwrap();
        for name in ["link", "new", "file"] {
            let error = own_folder(&path(name)).unwrap_err();
            assert!(error.message.contains("DCFORGE_RUN_DIR"), "{error}");
        }
    }
}
