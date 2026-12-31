//! Changes in the settings of other programs, which can be undone.

use crate::bridge::settings;
use crate::error::{Error, Result};
use crate::js::Obj;
use crate::paths;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;

/// One setting. The names of a path have dots between them, and `[]` at the end is an entry of a
/// list. Without any name it is the text of a whole file.
#[derive(Clone, Debug)]
pub struct Change {
    pub file: String,
    pub setting: String,
    pub what: What,
    /// The sandbox of the tool allows more with it.
    pub loosens_sandbox: bool,
}

#[derive(Clone, Debug)]
pub enum What {
    Add(Value),
    Remove(Value),
}

/// A file with settings, as it is now.
pub struct File {
    path: String,
    /// None if it does not exist.
    text: Option<String>,
    value: Value,
}

impl File {
    pub fn read(path: &str) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            text => Some(text.map_err(|e| Error::open(&e, path))?),
        };
        let error = |why: &str| {
            Error::described(format!(
                "'{path}' can't be used: {why}. Nothing was changed."
            ))
        };
        let value = match text.as_deref().map(str::trim) {
            None | Some("") => json!({}),
            Some(text) => serde_json::from_str(text).map_err(|e| error(&e.to_string()))?,
        };
        if !value.is_object() {
            return Err(error("It has no JSON object"));
        }
        Ok(File {
            path: path.to_owned(),
            text,
            value,
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn get(&self, setting: &str) -> &Value {
        let names = setting.split('.');
        names.fold(&self.value, |value, name| &value[name])
    }

    /// The change for a setting that is not there yet.
    pub fn missing(&self, setting: &str, new: Value) -> Result<Option<Change>> {
        let names = setting.trim_end_matches("[]");
        let mut value = &self.value;
        let mut names = names.split('.').peekable();
        while let Some(name) = names.next() {
            value = &value[name];
            let is_list = names.peek().is_none() && setting.ends_with("[]");
            let is_last = names.peek().is_none() && !is_list;
            let is_right = value.is_null()
                || is_last
                || if is_list {
                    value.is_array()
                } else {
                    value.is_object()
                };
            if !is_right {
                return Err(Error::described(format!(
                    "'{name}' in '{}' has another type than expected. Nothing was changed.",
                    self.path
                )));
            }
        }
        if has(&self.value, setting, &new) {
            return Ok(None);
        }
        Ok(Some(Change {
            file: self.path.clone(),
            setting: setting.to_owned(),
            what: What::Add(new),
            loosens_sandbox: false,
        }))
    }
}

/// What the file should have. Also removes what another version of dcforge added.
pub fn plan(file: &str, wanted: Vec<(&str, Value)>, backup: &str) -> Result<Vec<Change>> {
    let current = File::read(file)?;
    let is_old = |change: &Change| match &change.what {
        What::Remove(old) => !wanted
            .iter()
            .any(|(setting, value)| (*setting, value) == (change.setting.as_str(), old)),
        What::Add(_) => false,
    };
    let old = added(file, backup)?;
    let mut changes: Vec<_> = old.into_iter().filter(is_old).collect();
    for (setting, value) in &wanted {
        changes.extend(current.missing(setting, value.clone())?);
    }
    Ok(changes)
}

/// Whether nothing follows after what the changes remove from lists.
pub fn are_last(changes: &[Change]) -> Result<bool> {
    for change in changes {
        let file = File::read(&change.file)?;
        let names = change.setting.trim_end_matches("[]");
        let last = file.get(names).as_array().and_then(|list| list.last());
        if let (What::Remove(old), Some(last)) = (&change.what, last) {
            if last != old {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn has(value: &Value, setting: &str, wanted: &Value) -> bool {
    let names = setting.trim_end_matches("[]").split('.');
    let found = names.fold(value, |value, name| &value[name]);
    match found.as_array().filter(|_| setting.ends_with("[]")) {
        Some(list) => list.contains(wanted),
        None => found == wanted,
    }
}

fn add(value: &mut Value, setting: &str, new: &Value) {
    let names = setting.trim_end_matches("[]").split('.');
    let target = names.fold(value, |value, name| &mut value[name]);
    match target {
        Value::Array(list) if setting.ends_with("[]") => list.push(new.clone()),
        target if setting.ends_with("[]") => *target = json!([new]),
        target => *target = new.clone(),
    }
}

/// Also removes what is empty then.
fn remove(value: &mut Value, setting: &str, old: &Value) {
    let (name, rest) = match setting.split_once('.') {
        Some((name, rest)) => (name, Some(rest)),
        None => (setting.trim_end_matches("[]"), None),
    };
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let Some(inner) = object.get_mut(name) else {
        return;
    };
    let is_empty = match (rest, inner) {
        (Some(rest), inner) => {
            remove(inner, rest, old);
            inner.as_object().is_some_and(Obj::is_empty)
        }
        (None, Value::Array(list)) if setting.ends_with("[]") => {
            let last = list.iter().rposition(|v| v == old);
            last.map(|index| list.remove(index));
            list.is_empty()
        }
        (None, inner) => inner == old,
    };
    if is_empty {
        object.shift_remove(name);
    }
}

/// With the indentation of the old text.
fn to_text(value: &Value, old: Option<&str>) -> String {
    let indent = old.and_then(|text| {
        let line = text.lines().find(|l| l.starts_with([' ', '\t']))?;
        Some(&line[..line.len() - line.trim_start().len()])
    });
    // Text has no line breaks in JSON, so all lines begin with the indentation.
    let text = format!("{value:#}");
    let lines = text.lines().map(|line| {
        let rest = line.trim_start_matches(' ');
        indent.unwrap_or("  ").repeat((line.len() - rest.len()) / 2) + rest
    });
    let text = lines.collect::<Vec<_>>().join("\n");
    if old.map_or(true, |old| old.ends_with('\n')) {
        return text + "\n";
    }
    text
}

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

/// What a file was before, and what we did to it.
#[derive(Default)]
struct Record {
    original: Option<String>,
    /// The hash of the file after our last change. Empty if somebody else changed it in between.
    written: String,
    added: Vec<(String, Value)>,
}

impl Record {
    fn path(file: &str, backup: &str) -> String {
        format!(
            "{backup}/{}.json",
            file.replace('%', "%25").replace('/', "%")
        )
    }

    fn read(file: &str, backup: &str) -> Result<Option<Self>> {
        let Some(value) = settings::read(&Self::path(file, backup))? else {
            return Ok(None);
        };
        let value = &value["file"];
        let added = value["added"].as_array().into_iter().flatten();
        let added = added.filter_map(|a| Some((a[0].as_str()?.to_owned(), a[1].clone())));
        Ok(Some(Record {
            original: value["original"].as_str().map(str::to_owned),
            written: value["written"].as_str().unwrap_or_default().to_owned(),
            added: added.collect(),
        }))
    }

    fn write(&self, file: &str, backup: &str) -> Result<()> {
        std::fs::create_dir_all(backup)?;
        let value =
            json!({"original": self.original, "written": self.written, "added": self.added});
        settings::write(&Self::path(file, backup), "file", value)
    }
}

/// The changes that remove what we added, if it is still there.
pub fn added(file: &str, backup: &str) -> Result<Vec<Change>> {
    let Some(record) = Record::read(file, backup)? else {
        return Ok(Vec::new());
    };
    let current = File::read(file)?;
    let is_there = |(setting, value): &(String, Value)| has(&current.value, setting, value);
    let changes = record.added.into_iter().filter(is_there);
    let changes = changes.map(|(setting, value)| Change {
        file: file.to_owned(),
        setting,
        what: What::Remove(value),
        loosens_sandbox: false,
    });
    Ok(changes.collect())
}

/// Makes the changes, and keeps what was before in the folder `backup`. If nobody else changed a
/// file until all of ours is removed, it gets back exactly what it had.
pub fn apply(changes: &[Change], backup: &str) -> Result<()> {
    let mut files: Vec<&str> = changes.iter().map(|c| c.file.as_str()).collect();
    files.dedup();
    for file in files {
        let whole = changes
            .iter()
            .find(|c| c.file == file && c.setting.is_empty());
        if let Some(change) = whole {
            match &change.what {
                What::Add(text) => replace(file, None, text.as_str())?,
                What::Remove(text) => replace(file, text.as_str(), None)?,
            }
            continue;
        }
        apply_to(file, changes.iter().filter(|c| c.file == file), backup)?;
    }
    Ok(())
}

fn apply_to<'a>(path: &str, changes: impl Iterator<Item = &'a Change>, backup: &str) -> Result<()> {
    let File {
        text, value: old, ..
    } = File::read(path)?;
    let known = Record::read(path, backup)?;
    // Without anything of ours, it is from another time.
    let known = known.filter(|r| r.added.iter().any(|(s, v)| has(&old, s, v)));
    let mut record = known.unwrap_or_else(|| Record {
        original: text.clone(),
        written: hash(text.as_deref().unwrap_or_default()),
        added: Vec::new(),
    });
    let is_ours = record.written == hash(text.as_deref().unwrap_or_default());
    let mut value = old;
    for change in changes {
        match &change.what {
            What::Add(new) => {
                add(&mut value, &change.setting, new);
                record.added.push((change.setting.clone(), new.clone()));
            }
            What::Remove(old) => {
                remove(&mut value, &change.setting, old);
                let is_other = |a: &(String, Value)| (&a.0, &a.1) != (&change.setting, old);
                record.added.retain(is_other);
            }
        }
    }
    let is_done = record.added.is_empty();
    let is_empty = value.as_object().is_some_and(Obj::is_empty);
    let new = if is_done && is_ours {
        record.original.clone()
    } else if is_done && record.original.is_none() && is_empty {
        None
    } else {
        Some(to_text(&value, text.as_deref()))
    };
    record.written = match &new {
        Some(new) if is_ours => hash(new),
        _ => String::new(),
    };
    if !is_done {
        // First, so that it is never lost.
        record.write(path, backup)?;
    }
    replace(path, text.as_deref(), new.as_deref())?;
    if is_done {
        let _ = std::fs::remove_file(Record::path(path, backup));
        let _ = std::fs::remove_dir(backup);
    }
    Ok(())
}

/// Where the links lead, also if nothing is there yet.
fn follow(path: &str) -> String {
    let mut path = path.to_owned();
    for _ in 0..40 {
        let Ok(next) = std::fs::read_link(&path) else {
            break;
        };
        path = paths::resolve(paths::dirname(&path), &next.to_string_lossy());
    }
    let real = std::fs::canonicalize(&path);
    real.map_or(path, |p| p.to_string_lossy().into_owned())
}

/// Others see the old or the new file. Links stay.
fn replace(path: &str, old: Option<&str>, new: Option<&str>) -> Result<()> {
    let real = follow(path);
    if std::fs::read_to_string(&real).ok().as_deref() != old {
        return Err(Error::described(format!(
            "Another program changed '{path}' at the same time. Try again."
        )));
    }
    let Some(new) = new else {
        return std::fs::remove_file(&real).map_err(|e| Error::open(&e, path));
    };
    std::fs::create_dir_all(paths::dirname(&real))?;
    let mode = std::fs::metadata(&real).map_or(0o600, |i| i.permissions().mode() & 0o7777);
    let next = format!("{real}.{}", paths::unique_name());
    let written = paths::write_new(next.as_ref(), new.as_bytes(), 0o600).and_then(|()| {
        std::fs::set_permissions(&next, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&next, &real)?;
        Ok(())
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&next);
    }
    written.map_err(|e| Error::described(format!("'{path}' can't be changed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    struct Setup {
        folder: BuildFolder,
    }

    impl Setup {
        fn new(text: Option<&str>) -> Self {
            let setup = Setup {
                folder: BuildFolder::create().unwrap(),
            };
            if let Some(text) = text {
                std::fs::write(setup.file(), text).unwrap();
            }
            setup
        }

        fn path(&self, name: &str) -> String {
            self.folder.0.join(name).to_str().unwrap().to_owned()
        }

        fn file(&self) -> String {
            self.path("settings.json")
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.file()).unwrap()
        }

        fn add(&self, setting: &str, value: Value) -> Vec<Change> {
            let file = File::read(&self.file()).unwrap();
            let change = file.missing(setting, value).unwrap();
            change.into_iter().collect()
        }

        fn apply(&self, changes: &[Change]) {
            apply(changes, &self.path("backup")).unwrap();
        }

        fn remove(&self) {
            let changes = added(&self.file(), &self.path("backup")).unwrap();
            self.apply(&changes);
        }
    }

    #[test]
    fn restores_bytes() {
        let texts = [
            "{\n    \"a\": 1.50,\n    \"hooks\": {\"X\": [ ]},\n    \"env\": {}\n}",
            "{}\n",
            "{\"b\":\"\\u00e9\"}",
            "\n",
        ];
        for text in texts {
            let setup = Setup::new(Some(text));
            setup.apply(&setup.add("env.A", json!("b")));
            setup.apply(&setup.add("hooks.X[]", json!({"c": 1})));
            assert_ne!(setup.text(), text);
            setup.remove();
            assert_eq!(setup.text(), text);
            // There is nothing left of the first time.
            std::fs::write(setup.file(), "{\"new\": 1}").unwrap();
            setup.apply(&setup.add("env.A", json!("b")));
            setup.remove();
            assert_eq!(setup.text(), "{\"new\": 1}");
        }
        let setup = Setup::new(None);
        setup.apply(&setup.add("env.A", json!("b")));
        assert_eq!(setup.text(), "{\n  \"env\": {\n    \"A\": \"b\"\n  }\n}\n");
        setup.remove();
        assert!(!std::path::Path::new(&setup.file()).exists());
    }

    #[test]
    fn keeps_later_edits() {
        let setup = Setup::new(Some("{\n    \"z\": 1,\n    \"list\": [3]\n}"));
        setup.apply(&setup.add("list[]", json!(4)));
        setup.apply(&setup.add("env.A", json!("b")));
        assert_eq!(setup.text(), "{\n    \"z\": 1,\n    \"list\": [\n        3,\n        4\n    ],\n    \"env\": {\n        \"A\": \"b\"\n    }\n}");
        let edited = setup
            .text()
            .replace("3,", "2,\n 3,")
            .replace("\"z\"", "\"y\": 0, \"z\"");
        std::fs::write(setup.file(), edited).unwrap();
        setup.apply(&setup.add("env.B", json!("c")));
        setup.remove();
        let value: Value = serde_json::from_str(&setup.text()).unwrap();
        assert_eq!(value.to_string(), r#"{"y":0,"z":1,"list":[2,3]}"#);
        // The user removed ours.
        let setup = Setup::new(None);
        setup.apply(&setup.add("env.A", json!("b")));
        std::fs::write(setup.file(), "{\"env\": {\"A\": \"other\"}}").unwrap();
        setup.remove();
        assert_eq!(setup.text(), "{\"env\": {\"A\": \"other\"}}");
    }

    #[test]
    fn keeps_links_and_mode() {
        let setup = Setup::new(None);
        std::fs::create_dir(setup.path("dotfiles")).unwrap();
        let real = setup.path("dotfiles/real.json");
        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink("dotfiles/real.json", setup.file()).unwrap();
        setup.apply(&setup.add("a", json!(1)));
        let is_link = |path: &str| std::fs::symlink_metadata(path).unwrap().is_symlink();
        assert!(is_link(&setup.file()) && setup.text().contains("\"a\": 1"));
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        setup.remove();
        assert!(is_link(&setup.file()) && setup.text() == "{}");
        assert_eq!(
            std::fs::read_dir(setup.path("dotfiles")).unwrap().count(),
            1
        );
    }

    /// The folder of the link can be on a drive that is not there, or its file comes later.
    #[test]
    fn keeps_links_to_nothing() {
        let setup = Setup::new(None);
        std::os::unix::fs::symlink("dotfiles/first", setup.file()).unwrap();
        std::fs::create_dir(setup.path("dotfiles")).unwrap();
        std::os::unix::fs::symlink("real.json", setup.path("dotfiles/first")).unwrap();
        let is_link = |path: &str| std::fs::symlink_metadata(path).unwrap().is_symlink();
        setup.apply(&setup.add("a", json!(1)));
        let real = setup.path("dotfiles/real.json");
        assert!(is_link(&setup.file()) && std::fs::metadata(&real).unwrap().is_file());
        setup.remove();
        assert!(is_link(&setup.file()) && !std::path::Path::new(&real).exists());
        assert!(is_link(&setup.path("dotfiles/first")));
    }

    #[test]
    fn refuses_broken_json() {
        for text in ["{\"a\": 1,}", "[1]", "{ // comment\n}"] {
            let setup = Setup::new(Some(text));
            let error = File::read(&setup.file()).err().unwrap();
            assert!(error.to_string().contains("settings.json"), "{error}");
        }
        let setup = Setup::new(Some("{\"env\": 1, \"hooks\": {\"X\": {}}}"));
        for setting in ["env.A", "hooks.X[]"] {
            let file = File::read(&setup.file()).unwrap();
            assert!(file.missing(setting, json!("b")).is_err(), "{setting}");
        }
    }

    #[test]
    fn finds_only_what_is_missing() {
        let setup = Setup::new(Some("{\"list\": [1, 2], \"a\": {\"b\": 1}}"));
        assert!(setup.add("list[]", json!(2)).is_empty());
        assert!(setup.add("a.b", json!(1)).is_empty());
        assert_eq!(setup.add("a.b", json!(2)).len(), 1);
        // What was there before is not ours.
        setup.apply(&setup.add("list[]", json!(3)));
        setup.remove();
        assert_eq!(setup.text(), "{\"list\": [1, 2], \"a\": {\"b\": 1}}");
    }
}
