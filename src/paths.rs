//! POSIX path functions with Node's lexical semantics (symlinks are not resolved).

use crate::error::{Error, Result};
use std::ffi::CStr;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// `path.posix.resolve(base, path)`; `base` must be absolute.
pub fn resolve(base: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{base}/{path}")
    };
    let mut parts = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `path.resolve(path)`.
pub fn absolute(path: &str) -> String {
    resolve(&cwd(), path)
}

pub fn cwd() -> String {
    std::env::current_dir().map_or_else(|_| "/".into(), |d| d.to_string_lossy().into_owned())
}

pub fn basename(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

pub fn dirname(path: &str) -> &str {
    match path.trim_end_matches('/').rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

/// `path.relative(from, to)` for `to` inside of `from`, otherwise with `..`.
pub fn relative(from: &str, to: &str) -> String {
    let split = |p: &str| {
        p.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (from, to): (Vec<String>, Vec<String>) = (split(from), split(to));
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let up = std::iter::repeat("..".to_owned()).take(from.len() - common);
    up.chain(to[common..].iter().cloned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Something that is different each time.
pub fn unique_name() -> String {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    format!(
        "{}-{}-{}",
        std::process::id(),
        time.map_or(0, |t| t.as_nanos()),
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}

/// `os.tmpdir()`.
pub fn tmpdir() -> String {
    let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let path = ["TMPDIR", "TMP", "TEMP"].into_iter().find_map(var);
    let path = path.unwrap_or_else(|| "/tmp".into());
    match path.strip_suffix('/') {
        Some(stripped) if !stripped.is_empty() => stripped.to_owned(),
        _ => path,
    }
}

fn user_name() -> Option<String> {
    // SAFETY: The result is null or valid until the next call, which we make from one thread.
    unsafe {
        let user = libc::getpwuid(libc::geteuid());
        let name = user.as_ref().map(|u| CStr::from_ptr(u.pw_name));
        name.map(|n| n.to_string_lossy().into_owned())
    }
}

/// Creates the folder for files that are kept between runs, which only we can write to: others could
/// otherwise change what is built, as all users can create folders in `/tmp`.
pub fn create_cache_folder() -> Result<String> {
    let folder = cache_folder();
    create_own_folder(&folder)?;
    Ok(folder)
}

fn create_own_folder(folder: &str) -> Result<()> {
    if let Some(parent) = std::path::Path::new(folder).parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(folder) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        result => return Ok(result?),
    }
    let metadata = std::fs::symlink_metadata(folder)?;
    // SAFETY: Always succeeds.
    let user = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != user && user != 0 {
        return Err(Error::new(format!("'{folder}' belongs to another user. Remove it, or set TMPDIR to a folder that only you can write to.")));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes a file in a folder with content of others. If there is a link with that name, it is
/// replaced and not followed.
pub fn write_new(path: &std::path::Path, content: &[u8], mode: u32) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        std::fs::remove_file(path)?;
    }
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.write(true).create_new(true).mode(mode).open(path)?;
    Ok(file.write_all(content)?)
}

/// The folder for files that are kept between runs, shared with upstream's CLI.
fn cache_folder() -> String {
    static FOLDER: OnceLock<String> = OnceLock::new();
    let get = || {
        let name = if cfg!(target_os = "linux") {
            let user = user_name().unwrap_or_else(|| "unknown".into());
            format!("devcontainercli-{user}")
        } else {
            "devcontainercli".to_owned()
        };
        resolve(&tmpdir(), &name)
    };
    FOLDER.get_or_init(get).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_own_folder() {
        let folder = format!("{}/dcforge-own-{}", tmpdir(), unique_name());
        let mode = || std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
        create_own_folder(&folder).unwrap();
        assert_eq!(mode(), 0o700);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o777)).unwrap();
        create_own_folder(&folder).unwrap();
        assert_eq!(mode(), 0o700);
        let (file, link) = (format!("{folder}/file"), format!("{folder}/link"));
        std::fs::write(&file, "a").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        write_new(link.as_ref(), b"b", 0o600).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"a");
        assert_eq!(std::fs::read(&link).unwrap(), b"b");
        std::fs::remove_dir_all(&folder).unwrap();
        // A link could lead to somebody else's folder.
        std::os::unix::fs::symlink("/", &folder).unwrap();
        assert!(create_own_folder(&folder).is_err());
        std::fs::remove_file(&folder).unwrap();
    }

    #[test]
    fn like_node() {
        assert_eq!(resolve("/a/b", "../c/./d/"), "/a/c/d");
        assert_eq!(resolve("/a", "/x/../.."), "/");
        assert_eq!(basename("/a/b/"), "b");
        assert_eq!(basename("/"), "");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("/a/b"), "/a");
        assert_eq!(relative("/a/b", "/a/b/c/d"), "c/d");
        assert_eq!(relative("/a/b", "/a/c"), "../c");
        assert_eq!(relative("/a", "/a"), "");
    }
}
