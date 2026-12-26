//! Tar archives, compressed or not, as they are used to distribute Features.

use crate::error::{Error, Result};
use std::io::{Cursor, Read};
use std::path::{Component, Path};

/// What an archive can contain at most, as a small download can expand to fill the disk. Features
/// and Templates are usually below 1 MB.
const MAX_TOTAL_SIZE: u64 = 1 << 30;
const MAX_ENTRIES: usize = 100_000;
/// For a file that is read into memory.
const MAX_FILE_SIZE: u64 = 16 << 20;

/// Fails when there is more to read than allowed.
struct Limited<R> {
    reader: R,
    left: u64,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read(buffer)?;
        let left = self.left.checked_sub(n as u64);
        self.left = left.ok_or_else(|| std::io::Error::other("the archive is too large"))?;
        Ok(n)
    }
}

fn open(content: &[u8], limit: u64) -> tar::Archive<Limited<Box<dyn Read + '_>>> {
    let reader = Cursor::new(content);
    let reader: Box<dyn Read> = if content.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::MultiGzDecoder::new(reader))
    } else {
        Box::new(reader)
    };
    tar::Archive::new(Limited {
        reader,
        left: limit,
    })
}

/// The content of `./<name>`.
pub fn read(content: &[u8], name: &str) -> Result<Option<Vec<u8>>> {
    let path = format!("./{name}");
    for entry in open(content, MAX_TOTAL_SIZE).entries()? {
        let mut entry = entry?;
        if entry.path_bytes() == path.as_bytes() {
            if entry.size() > MAX_FILE_SIZE {
                return Err(Error::new(format!("{name} in the archive is too large.")));
            }
            let mut result = Vec::new();
            entry.read_to_end(&mut result)?;
            return Ok(Some(result));
        }
    }
    Ok(None)
}

/// Archives a folder like upstream, uncompressed and with all paths starting with `./`, and with
/// other content for one of the files. The owner is not included and the times are those of the
/// files, so that archiving the same files again gives the same archive.
pub fn create(folder: &Path, replaced: (&str, &[u8])) -> Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    add_folder(&mut builder, folder, Path::new("."), replaced)?;
    Ok(builder.into_inner()?)
}

fn add_folder(
    builder: &mut tar::Builder<Vec<u8>>,
    folder: &Path,
    name: &Path,
    replaced: (&str, &[u8]),
) -> Result<()> {
    let header = |path: &Path| -> Result<tar::Header> {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&path.symlink_metadata()?);
        header.set_uid(0);
        header.set_gid(0);
        Ok(header)
    };
    // The `tar` crate would leave out the dot.
    let append = |builder: &mut tar::Builder<Vec<u8>>,
                  mut header: tar::Header,
                  name: &str,
                  content: &[u8]| {
        header.set_size(content.len() as u64);
        let field = &mut header.as_old_mut().name;
        if name.len() <= field.len() {
            field.fill(0);
            field[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            builder.append(&header, content)
        } else {
            builder.append_data(&mut header, name, content)
        }
    };
    append(
        builder,
        header(folder)?,
        &format!("{}/", name.display()),
        &[],
    )?;
    let mut entries: Vec<_> = std::fs::read_dir(folder)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if entry.file_name() == ".git" {
            continue;
        }
        let (path, kind) = (entry.path(), entry.file_type()?);
        let name = name.join(entry.file_name());
        if kind.is_dir() {
            add_folder(builder, &path, &name, replaced)?;
        } else if kind.is_symlink() {
            let mut header = header(&path)?;
            header.set_size(0);
            builder.append_link(&mut header, &name, std::fs::read_link(&path)?)?;
        } else if kind.is_file() {
            let name = name.to_string_lossy();
            let content = if name.strip_prefix("./") == Some(replaced.0) {
                replaced.1.to_vec()
            } else {
                std::fs::read(&path)?
            };
            append(builder, header(&path)?, &name, &content)?;
        }
    }
    Ok(())
}

/// Extracts the entries accepted by the filter, and returns the names of the files relative to the
/// folder. Nothing is written outside of the folder.
pub fn extract(
    content: &[u8],
    folder: &Path,
    filter: impl Fn(&str) -> bool,
) -> Result<Vec<String>> {
    extract_limited(content, folder, filter, MAX_TOTAL_SIZE)
}

fn extract_limited(
    content: &[u8],
    folder: &Path,
    filter: impl Fn(&str) -> bool,
    limit: u64,
) -> Result<Vec<String>> {
    std::fs::create_dir_all(folder)?;
    let mut archive = open(content, limit);
    // As if created with the usual umask, whatever the archive says.
    archive.set_mask(0o022);
    let mut files = Vec::new();
    let mut left = limit;
    for (index, entry) in archive.entries()?.enumerate() {
        let mut entry = entry?;
        // Sparse files can be much larger than their part of the archive.
        let size = left.checked_sub(entry.size());
        left = size
            .filter(|_| index < MAX_ENTRIES)
            .ok_or_else(|| Error::new("The archive is too large."))?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        if !filter(&name) || !links_inside(&entry, folder) {
            continue;
        }
        if entry.unpack_in(folder)? && entry.header().entry_type().is_file() {
            // It was written there without the slash.
            files.push(name.trim_start_matches('/').to_owned());
        }
    }
    Ok(files)
}

/// Whether an entry is not a symbolic link that leads out of the folder. What we or others write
/// later could end up elsewhere otherwise.
fn links_inside<R: Read>(entry: &tar::Entry<R>, folder: &Path) -> bool {
    if !entry.header().entry_type().is_symlink() {
        return true;
    }
    let (Ok(Some(link)), Ok(path)) = (entry.link_name(), entry.path()) else {
        return false;
    };
    // The folder of the link can be behind other links.
    let names = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)));
    let place: std::path::PathBuf = names.collect();
    let parent = folder.join(place.parent().unwrap_or(Path::new("")));
    let depth = match (parent.canonicalize(), folder.canonicalize()) {
        (Ok(parent), Ok(folder)) => match parent.strip_prefix(folder) {
            Ok(inside) => inside.components().count(),
            Err(_) => return false,
        },
        // There are no links in what does not exist yet.
        _ if !path.components().any(|c| c == Component::ParentDir) => {
            let existing = parent.ancestors().find(|p| p.exists());
            let real = existing.and_then(|p| p.canonicalize().ok());
            let inside = folder.canonicalize().ok().zip(real.as_deref());
            let missing = existing.and_then(|p| parent.strip_prefix(p).ok());
            match inside.zip(missing) {
                Some(((folder, real), missing)) => match real.strip_prefix(folder) {
                    Ok(inside) => inside.components().count() + missing.components().count(),
                    Err(_) => return false,
                },
                None => return false,
            }
        }
        _ => return false,
    };
    // `..` is only safe at the start: after a name, it depends on where that leads.
    let up = link
        .components()
        .take_while(|c| *c == Component::ParentDir)
        .count();
    let rest = link.components().skip(up);
    let is_plain = |c| matches!(c, Component::Normal(_) | Component::CurDir);
    up <= depth && rest.into_iter().all(is_plain)
}

/// Whether an extracted file is really in the folder. A later entry can have replaced it, or one of
/// its folders, by a link.
pub fn is_inside(folder: &Path, name: &str) -> bool {
    let is_plain = |c| matches!(c, Component::Normal(_) | Component::CurDir);
    let path = folder.join(name);
    let is_file = path.symlink_metadata().is_ok_and(|m| m.is_file());
    let real = |p: &Path| p.canonicalize().ok();
    let parent = path.parent().and_then(real);
    let is_child = parent
        .zip(real(folder))
        .is_some_and(|(parent, folder)| parent.starts_with(folder));
    Path::new(name).components().all(is_plain) && is_file && is_child
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn archive(files: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, content) in files {
            let mut header = tar::Header::new_gnu();
            // Set directly, as `..` is refused otherwise.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_size(content.len() as u64);
            header.set_mode(0o777);
            header.set_cksum();
            builder.append(&header, content.as_bytes()).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn reads_and_extracts() {
        let content = archive(&[
            ("./a", "1"),
            ("./b/c", "2"),
            ("./.x", "3"),
            ("../evil", "4"),
        ]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gzip.write_all(&content).unwrap();
        for content in [&content, &gzip.finish().unwrap()] {
            assert_eq!(read(content, "a").unwrap().unwrap(), b"1");
            assert_eq!(read(content, "c").unwrap(), None);
            let folder = std::env::temp_dir().join(format!("dcforge-tar-{}", std::process::id()));
            let target = folder.join("target");
            extract(content, &target, |p| !p.starts_with("./.")).unwrap();
            assert_eq!(std::fs::read(target.join("b/c")).unwrap(), b"2");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = target.join("b/c").metadata().unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o755);
            }
            assert!(!target.join(".x").exists());
            assert!(!folder.join("evil").exists());
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    fn entry(name: &str, kind: tar::EntryType, link: &str, content: &[u8]) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header.set_entry_type(kind);
        header.set_size(content.len() as u64);
        header.set_mode(0o6777);
        header.set_cksum();
        let mut result = header.as_bytes().to_vec();
        result.extend_from_slice(content);
        result.resize(result.len().next_multiple_of(512), 0);
        result
    }

    /// Extracts to `target` in a new folder, where `outside` has a file `secret`.
    fn extract_malicious(name: &str, entries: &[Vec<u8>]) -> (Result<Vec<String>>, TestFolder) {
        let folder =
            std::env::temp_dir().join(format!("dcforge-tar-{name}-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("outside")).unwrap();
        std::fs::write(folder.join("outside/secret"), "original").unwrap();
        let content = entries.concat();
        let result = extract(&content, &folder.join("target"), |_| true);
        (result, TestFolder(folder))
    }

    struct TestFolder(std::path::PathBuf);

    impl TestFolder {
        fn is_unchanged(&self) -> bool {
            let outside = std::fs::read_dir(self.0.join("outside")).unwrap().count();
            let others = std::fs::read_dir(&self.0).unwrap().count();
            let secret = std::fs::read(self.0.join("outside/secret")).unwrap();
            outside == 1 && others == 2 && secret == b"original"
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn stays_in_the_folder() {
        use tar::EntryType as T;
        let file = |name: &str| entry(name, T::Regular, "", b"evil");
        for (name, entries) in [
            ("parent", vec![file("../outside/secret")]),
            ("inner", vec![file("./a/../../outside/secret")]),
            (
                "link-folder",
                vec![
                    entry("d", T::Symlink, "../outside", b""),
                    file("d/secret"),
                    file("d/new"),
                ],
            ),
            (
                "link-file",
                vec![entry("f", T::Symlink, "../outside/secret", b""), file("f")],
            ),
            (
                "hard-link",
                vec![entry("h", T::Link, "../outside/secret", b""), file("h")],
            ),
            (
                "link-chain",
                vec![
                    entry("a", T::Symlink, ".", b""),
                    entry("a/b", T::Symlink, "..", b""),
                    file("b/outside/secret"),
                ],
            ),
        ] {
            let (result, folder) = extract_malicious(name, &entries);
            assert!(folder.is_unchanged(), "{name}: {result:?}");
        }
    }

    #[test]
    fn keeps_only_links_inside() {
        use tar::EntryType as T;
        let link = |name, target| entry(name, T::Symlink, target, b"");
        let entries = [
            link("absolute", "/etc/passwd"),
            link("up", "../outside/secret"),
            link("new/folder/up", "../../../outside"),
            link("new/folder/ok", "../../a"),
            link("same", "."),
            link("same/up", ".."),
            link("deep", "new/folder"),
            // The parent of `deep` is `new`.
            link("tricky", "deep/../../.."),
            link("ok", "./b/c"),
        ];
        let (result, folder) = extract_malicious("links", &entries);
        result.unwrap();
        let target = folder.0.join("target");
        let is_link = |name: &str| target.join(name).symlink_metadata().is_ok();
        for name in ["absolute", "up", "new/folder/up", "same/up", "tricky"] {
            assert!(!is_link(name), "{name}");
        }
        for name in ["new/folder/ok", "same", "deep", "ok"] {
            assert!(is_link(name), "{name}");
        }
    }

    #[test]
    fn names_are_relative() {
        let outside = std::env::temp_dir().join("dcforge-absolute-entry");
        let path = outside.to_str().unwrap();
        let entries = [entry(path, tar::EntryType::Regular, "", b"evil")];
        let (result, folder) = extract_malicious("absolute", &entries);
        assert!(!outside.exists());
        let names = result.unwrap();
        assert_eq!(names, [path.trim_start_matches('/')]);
        assert!(is_inside(&folder.0.join("target"), &names[0]));
        assert!(!is_inside(&folder.0.join("target"), path));
    }

    #[test]
    fn finds_replaced_files() {
        use tar::EntryType as T;
        let entries = [
            entry("x", T::Regular, "", b"1"),
            entry("y", T::Regular, "", b"2"),
            entry("x", T::Symlink, "y", b""),
        ];
        let (result, folder) = extract_malicious("replaced", &entries);
        assert_eq!(result.unwrap(), ["x", "y"]);
        let target = folder.0.join("target");
        assert!(!is_inside(&target, "x"));
        assert!(is_inside(&target, "y"));
        assert!(!is_inside(&target, "../outside/secret"));
    }

    #[test]
    fn limits_the_size() {
        let content = entry("a", tar::EntryType::Regular, "", &[0; 4000]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gzip.write_all(&content).unwrap();
        let folder = std::env::temp_dir().join(format!("dcforge-tar-size-{}", std::process::id()));
        for content in [&content, &gzip.finish().unwrap()] {
            let extract = |limit| extract_limited(content, &folder, |_| true, limit);
            assert!(extract(1000).is_err());
            assert_eq!(extract(10_000).unwrap(), ["a"]);
        }
        // Setuid and similar bits are not kept.
        use std::os::unix::fs::PermissionsExt;
        let mode = folder.join("a").metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
        std::fs::remove_dir_all(folder).unwrap();

        let large = vec![b' '; MAX_FILE_SIZE as usize + 1];
        let content = entry("./m", tar::EntryType::Regular, "", &large);
        assert!(read(&content, "m").is_err());
    }
}
