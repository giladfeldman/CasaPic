//! `.casapic.ini`: the per-folder file that carries stars and edit recipes beside the photos,
//! modelled on Picasa's `.picasa.ini`. One section per photo; photos without a star or edits
//! have no section. Written atomically (temp file + rename) and marked hidden.
//!
//! ```text
//! [IMG_0001.jpg]
//! star=yes
//! filters=autolight=1,0.012,0.985;fill=1,0.4;
//! ```

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub const FILE_NAME: &str = ".casapic.ini";

/// The section holding the folder's own settings (its description), named as in Picasa's
/// `.picasa.ini`. Photo sections are named after files, which always have an extension.
pub const FOLDER_SECTION: &str = "Picasa";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub star: bool,
    pub filters: String,
    /// every other `key=value` line, kept as written (so nothing CasaPic does not know about
    /// yet, or that a later version wrote, is lost when the file is rewritten)
    pub extra: BTreeMap<String, String>,
}

impl Entry {
    fn is_empty(&self) -> bool {
        !self.star && self.filters.is_empty() && self.extra.values().all(|v| v.is_empty())
    }

    pub fn get(&self, key: &str) -> &str {
        self.extra.get(key).map(String::as_str).unwrap_or("")
    }

    /// Sets a value; an empty one removes the line.
    pub fn set(&mut self, key: &str, value: &str) {
        let v = value.replace(['\r', '\n'], " ");
        if v.trim().is_empty() {
            self.extra.remove(key);
        } else {
            self.extra.insert(key.to_string(), v);
        }
    }
}

pub fn path_for(folder: &Path) -> PathBuf {
    folder.join(FILE_NAME)
}

pub fn parse(text: &str) -> HashMap<String, Entry> {
    let mut out: HashMap<String, Entry> = HashMap::new();
    let mut cur: Option<String> = None;
    // some editors put a byte-order mark before the first line
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            cur = Some(name.to_string());
            out.entry(name.to_string()).or_default();
            continue;
        }
        let (Some(name), Some((k, v))) = (cur.as_ref(), line.split_once('=')) else { continue };
        let e = out.entry(name.clone()).or_default();
        match k.trim() {
            "star" => e.star = v.trim().eq_ignore_ascii_case("yes"),
            "filters" => e.filters = v.trim().to_string(),
            other => {
                e.extra.insert(other.to_string(), v.trim().to_string());
            }
        }
    }
    out.retain(|_, e| !e.is_empty());
    out
}

pub fn render(entries: &HashMap<String, Entry>) -> String {
    let sorted: BTreeMap<_, _> = entries.iter().filter(|(_, e)| !e.is_empty()).collect();
    let mut s = String::new();
    for (name, e) in sorted {
        s.push_str(&format!("[{name}]\r\n"));
        if e.star {
            s.push_str("star=yes\r\n");
        }
        if !e.filters.is_empty() {
            s.push_str(&format!("filters={}\r\n", e.filters));
        }
        for (k, v) in &e.extra {
            if !v.is_empty() {
                s.push_str(&format!("{k}={v}\r\n"));
            }
        }
    }
    s
}

/// The folder's entries for display; none when they cannot be read. Anything that writes them
/// back uses `read_checked`.
pub fn read(folder: &Path) -> HashMap<String, Entry> {
    read_checked(folder).unwrap_or_default()
}

/// The folder's entries. No file means no entries; a file that is there but cannot be read
/// (held by another program, damaged) is an error, never an empty list.
pub fn read_checked(folder: &Path) -> Result<HashMap<String, Entry>> {
    let path = path_for(folder);
    let mut wait = 25;
    loop {
        match std::fs::read_to_string(&path) {
            Ok(t) => return Ok(parse(&t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
            // 32, 33 = another program holds the file for a moment
            Err(e) if matches!(e.raw_os_error(), Some(32) | Some(33)) && wait <= 400 => {
                std::thread::sleep(std::time::Duration::from_millis(wait));
                wait *= 2;
            }
            Err(e) => return Err(e).with_context(|| format!("{} cannot be read, so nothing was changed", path.display())),
        }
    }
}

/// One rewrite at a time, so two changes at once do not undo each other.
static REWRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Updates one photo's entry and rewrites the folder's sidecar (or deletes it when empty).
pub fn update(folder: &Path, file_name: &str, f: impl FnOnce(&mut Entry)) -> Result<Entry> {
    let _one = REWRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_checked(folder)?;
    let mut e = take(folder, &mut all, file_name).unwrap_or_default();
    f(&mut e);
    if !e.is_empty() {
        all.insert(file_name.to_string(), e.clone());
    }
    write(folder, &all)?;
    Ok(e)
}

/// Changes any number of entries (photos, the folder, album sections) in one rewrite.
pub fn update_all(folder: &Path, f: impl FnOnce(&mut HashMap<String, Entry>)) -> Result<()> {
    let _one = REWRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_checked(folder)?;
    f(&mut all);
    all.retain(|_, e| !e.is_empty());
    write(folder, &all)
}

/// Takes an entry out, whatever the capitals of its name: Windows finds a file either way, and
/// a file can be renamed by capitals alone outside CasaPic. Where both names are files of their
/// own (a folder set to tell capitals apart), each keeps its notes.
pub fn take(folder: &Path, entries: &mut HashMap<String, Entry>, file_name: &str) -> Option<Entry> {
    let key = key_of(folder, entries, file_name)?;
    entries.remove(&key)
}

/// The section with the notes of `file_name`. To be asked while the file is still there.
pub(crate) fn key_of(folder: &Path, entries: &HashMap<String, Entry>, file_name: &str) -> Option<String> {
    if entries.contains_key(file_name) {
        return Some(file_name.to_string());
    }
    let key = entries.keys().find(|k| k.to_lowercase() == file_name.to_lowercase())?;
    let names: Vec<_> = std::fs::read_dir(folder).ok()?.flatten().map(|e| e.file_name()).collect();
    let both = names.iter().any(|n| **n == **key) && names.iter().any(|n| n == file_name);
    (!both).then(|| key.clone())
}

/// One photo's notes, for display.
pub fn notes_of(folder: &Path, file_name: &str) -> Entry {
    take(folder, &mut read(folder), file_name).unwrap_or_default()
}

/// A free section name to keep the notes of a photo that is away under, when another photo takes
/// its name. A file name cannot hold the colon, so no photo ever finds them by mistake.
pub(crate) fn older_key(entries: &HashMap<String, Entry>, file_name: &str) -> String {
    let first = format!("older:{file_name}");
    if !entries.contains_key(&first) {
        return first;
    }
    (2..).map(|n| format!("{first}:{n}")).find(|k| !entries.contains_key(k)).expect("a free name")
}

/// Keeps the notes stored for `file_name` under another name, so that a new photo of that name
/// starts without them. Returns where they are now, if there were any.
pub(crate) fn set_aside(folder: &Path, file_name: &str) -> Result<Option<String>> {
    if take(folder, &mut read_checked(folder)?, file_name).is_none() {
        return Ok(None);
    }
    let mut key = None;
    update_all(folder, |m| {
        if let Some(e) = take(folder, m, file_name) {
            let k = older_key(m, file_name);
            m.insert(k.clone(), e);
            key = Some(k);
        }
    })?;
    Ok(key)
}

fn write(folder: &Path, entries: &HashMap<String, Entry>) -> Result<()> {
    let target = path_for(folder);
    let text = render(entries);
    if text.is_empty() {
        if target.exists() {
            std::fs::remove_file(&target).with_context(|| format!("remove {}", target.display()))?;
        }
        return Ok(());
    }
    let tmp = folder.join(".casapic.ini.tmp");
    // on the disk before it takes the old file's place, so a power cut leaves one or the other
    std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()))
        .with_context(|| format!("write {}", tmp.display()))?;
    // A hidden target can refuse replacement on Windows; unhide it first.
    set_hidden(&target, false);
    let replaced = crate::save::rename_retrying(&tmp, &target);
    set_hidden(&target, true);
    if let Err(e) = replaced {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {}", target.display()));
    }
    Ok(())
}

pub(crate) fn set_hidden(path: &Path, hidden: bool) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW,
    };
    if !path.exists() {
        return;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let attr: FILE_FLAGS_AND_ATTRIBUTES = if hidden { FILE_ATTRIBUTE_HIDDEN } else { FILE_ATTRIBUTE_NORMAL };
    unsafe {
        let _ = SetFileAttributesW(windows::core::PCWSTR(wide.as_ptr()), attr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_empty_sections_dropped() {
        let text = "[a.jpg]\nstar=yes\n[b.jpg]\nfilters=fill=1,0.5;\n[c.jpg]\n";
        let m = parse(text);
        assert_eq!(m.len(), 2);
        assert!(m["a.jpg"].star);
        assert_eq!(m["b.jpg"].filters, "fill=1,0.5;");
        assert_eq!(parse(&render(&m)), m);
    }

    #[test]
    fn unknown_lines_survive_a_rewrite() {
        let text = "[Picasa]\ndescription=Summer at the lake\n[a.jpg]\nstar=yes\ncaption=Me, on the dock\nfuture=1,2,3\n";
        let m = parse(text);
        assert_eq!(m[FOLDER_SECTION].get("description"), "Summer at the lake");
        assert_eq!(m["a.jpg"].get("caption"), "Me, on the dock");
        let again = parse(&render(&m));
        assert_eq!(again, m);
        let mut e = again["a.jpg"].clone();
        e.set("caption", "two\nlines");
        assert_eq!(e.get("caption"), "two lines", "a value never breaks the file into lines");
        e.set("caption", "");
        assert_eq!(e.get("caption"), "");
    }

    #[test]
    fn update_writes_hidden_file_and_deletes_when_empty() {
        let d = tempfile::tempdir().unwrap();
        update(d.path(), "x.jpg", |e| e.star = true).unwrap();
        // second write must succeed although the file is now hidden
        update(d.path(), "x.jpg", |e| e.filters = "fill=1,0.3;".into()).unwrap();
        let m = read(d.path());
        assert_eq!(m["x.jpg"], Entry { star: true, filters: "fill=1,0.3;".into(), ..Default::default() });
        let attrs = std::fs::metadata(path_for(d.path())).unwrap();
        use std::os::windows::fs::MetadataExt;
        assert!(attrs.file_attributes() & 0x2 != 0, "sidecar should be hidden");
        update(d.path(), "x.jpg", |e| *e = Entry::default()).unwrap();
        assert!(!path_for(d.path()).exists());
    }
}
