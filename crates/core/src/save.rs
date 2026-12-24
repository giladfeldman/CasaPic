//! Save and Revert: the one place CasaPic changes a photo file, and only when asked.
//!
//! Save writes the edited picture over the photo (full size, JPEG, with everything else the
//! photo holds: `embed.rs`) after keeping the untouched original in the hidden
//! `.casapicoriginals` folder beside it, Picasa's pattern. That folder's own `.casapic.ini` keeps
//! the recipe that was saved, so the edits stay on record. Saving again keeps the first original:
//! it is never replaced. Revert puts the original back. Whether a kept original belongs to the
//! photo is decided by content, not by name (`store.rs`).
//!
//! Order of steps, so a failure at any point leaves a complete photo in place: the new file is
//! written to a temporary name first; then the original gets its second name in the originals
//! folder; then the new file takes the photo's name in one step.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};

use crate::export::{ExportOptions, render_jpeg};
use crate::recipe::{self, Op};
use crate::sidecar::{self, Entry};
use crate::store::{self, Kept, Original, Whose, originals_dir};
use crate::tags::{self, Labels};

pub use crate::store::{ORIGINALS, backup_of};

/// JPEG quality of a saved photo (exports let the user choose; Save keeps as much as it can).
const QUALITY: u8 = 95;

/// Changes to photo files wait for each other: each one looks at a photo and its original and
/// then acts on what it saw.
static CHANGE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    CHANGE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the photo has a saved change that Revert can undo. Asked again at every step of an
/// edit, so the last answer is remembered while neither file has changed.
pub fn is_saved(folder: &Path, file_name: &str) -> bool {
    type Seen = (PathBuf, [Option<(u64, SystemTime)>; 3]);
    static LAST: std::sync::Mutex<Option<(Seen, bool)>> = std::sync::Mutex::new(None);
    if !store::has_backup(folder, file_name).unwrap_or(false) {
        return false;
    }
    let photo = folder.join(file_name);
    let state = |p: &Path| std::fs::metadata(p).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
    let seen = (photo.clone(), [state(&photo), state(&backup_of(folder, file_name)), state(&sidecar::path_for(&originals_dir(folder)))]);
    if let Some((s, answer)) = &*LAST.lock().unwrap_or_else(|e| e.into_inner())
        && *s == seen
    {
        return *answer;
    }
    let kept = std::fs::read(&photo).map_err(anyhow::Error::from).and_then(|now| store::look_up(folder, file_name, &now));
    let answer = kept.is_ok_and(|k| matches!(k.whose, Whose::Own | Whose::Likely));
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((seen, answer));
    answer
}

/// Writes `ops` into the photo itself. The photo's sidecar recipe is cleared (its edits are now
/// in the pixels); the full recipe applied to the original is kept with the backup.
pub fn save(folder: &Path, file_name: &str, orientation: i64, ops: &[Op]) -> Result<()> {
    if ops.is_empty() {
        bail!("nothing to save: the photo has no edits");
    }
    let _one = one_at_a_time();
    let photo = checked_path(folder, file_name)?;
    // the notes beside the photo have to be readable before the photo is touched
    sidecar::read_checked(folder)?;
    let now = std::fs::read(&photo).with_context(|| format!("read {}", photo.display()))?;
    let kept = store::look_up(folder, file_name, &now)?;
    let jpeg = render_jpeg(&photo, orientation, ops, &ExportOptions { max_edge: None, quality: QUALITY })?;

    // the recipe that turns the original into the saved picture
    let from_original = kept.untouched || matches!(kept.whose, Whose::Nobody | Whose::Other);
    let before = if from_original { "" } else { &kept.entry.filters };
    let total = format!("{before}{}", recipe::to_string(ops));
    let done = put(folder, file_name, &now, &kept, &jpeg, total, &photo)?;

    let inside = tags::read(&jpeg);
    let notes = sidecar::update(folder, file_name, |e| {
        e.filters.clear();
        // tags and caption kept in the notes are in the photo now, unless they did not fit
        if inside == tags::union(tags::shown(e, &[]), &inside) {
            tags::put_in_notes(e, &Labels::default());
        }
    });
    if let Err(e) = notes {
        // with the edits both in the photo and in its notes, they would show twice
        return Err(match done.undo(folder, file_name, &now, &kept) {
            Ok(()) => e.context("the photo was not changed"),
            Err(u) => e.context(format!("the photo was saved, but its notes still list the edits (use Undo All Edits); going back failed too: {u:#}")),
        });
    }
    store::settle(folder, file_name);
    Ok(())
}

fn checked_path(folder: &Path, file_name: &str) -> Result<PathBuf> {
    if !crate::paths::is_plain_name(file_name) {
        bail!("not a file name: {file_name}");
    }
    Ok(folder.join(file_name))
}

/// Renames a file, waiting briefly while another program has it open. Windows refuses to
/// replace or move a file that a reader opened without sharing deletion (its own image decoder
/// making a thumbnail, a virus scanner, the search indexer); such readers let go within
/// moments, so this tries again for up to about 3 seconds before giving up.
pub fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut wait = 25;
    loop {
        match std::fs::rename(from, to) {
            // 5 = access denied (the target is held), 32 = in use (the source is held)
            Err(e) if matches!(e.raw_os_error(), Some(5) | Some(32)) && wait <= 800 => {
                std::thread::sleep(std::time::Duration::from_millis(wait));
                wait *= 2;
            }
            r => return r,
        }
    }
}

#[derive(Clone, Copy)]
struct Times {
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
}

fn times_of(path: &Path) -> Times {
    let m = std::fs::metadata(path).ok();
    Times { created: m.as_ref().and_then(|m| m.created().ok()), modified: m.as_ref().and_then(|m| m.modified().ok()) }
}

/// Writes `bytes` under a temporary name beside the photo, whole and on the disk.
fn write_beside(folder: &Path, file_name: &str, bytes: &[u8], times: Times) -> Result<PathBuf> {
    use std::os::windows::fs::FileTimesExt;
    let tmp = folder.join(format!(".{file_name}.casapic-save"));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        let mut t = std::fs::FileTimes::new();
        if let Some(c) = times.created {
            t = t.set_created(c);
        }
        if let Some(m) = times.modified {
            t = t.set_modified(m);
        }
        let _ = f.set_times(t); // some network disks keep no dates
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", tmp.display()));
    }
    Ok(tmp)
}

/// What `put` did, to undo it.
struct Done {
    first: bool,
    times: Times,
    older: Option<PathBuf>,
}

impl Done {
    /// Puts the photo and its original back as they were before `put`.
    fn undo(&self, folder: &Path, file_name: &str, before: &[u8], kept: &Kept) -> Result<()> {
        let photo = folder.join(file_name);
        if self.first {
            store::take_place(&backup_of(folder, file_name), &photo)?;
        } else {
            let tmp = write_beside(folder, file_name, before, self.times)?;
            store::take_place(&tmp, &photo)?;
        }
        self.undo_store(folder, file_name, kept);
        Ok(())
    }

    fn undo_store(&self, folder: &Path, file_name: &str, kept: &Kept) {
        let dir = originals_dir(folder);
        match (kept.whose, &self.older) {
            // the other picture's original never moved: its notes are untouched
            (Whose::Other, None) => {}
            (Whose::Other, Some(older)) => {
                let _ = store::set_entry(folder, file_name, Entry::default());
                store::move_back(folder, file_name, older, &kept.entry);
            }
            _ => {
                let _ = store::set_entry(folder, file_name, kept.entry.clone());
            }
        }
        store::remove_if_empty(&dir);
    }
}

/// Replaces the photo (`now` = its bytes) with `new`, after making sure that its original is
/// kept and on record with `filters`. The file keeps its creation date, and its modification
/// date too when that is the only date it has. `dated_as` = the file these come from.
fn put(folder: &Path, file_name: &str, now: &[u8], kept: &Kept, new: &[u8], filters: String, dated_as: &Path) -> Result<Done> {
    let photo = checked_path(folder, file_name)?;
    let mut times = times_of(dated_as);
    if crate::meta::from_bytes(new).taken.is_some() {
        times.modified = None;
    } else if new.len() == now.len() {
        // programs that compare size and date would otherwise miss the change
        times.modified = times.modified.map(|t| t + Duration::from_secs(1));
    }
    let mut done = Done { first: matches!(kept.whose, Whose::Nobody | Whose::Other), times: times_of(&photo), older: None };
    let tmp = write_beside(folder, file_name, new, times)?;
    let backup = backup_of(folder, file_name);
    let mut kept_now = false;
    let steps = (|| -> Result<()> {
        store::make_dir(folder)?;
        match kept.whose {
            Whose::Other => done.older = Some(store::move_to_older(folder, file_name)?),
            Whose::Likely => done.older = Some(store::keep_older(folder, file_name)?),
            Whose::Own | Whose::Nobody => {}
        }
        if done.first {
            store::keep_as(&photo, &backup).context("the untouched original could not be kept, so the photo was not changed")?;
            kept_now = true;
        }
        store::record(folder, file_name, kept, now, new, filters)?;
        store::take_place(&tmp, &photo)
    })();
    if let Err(e) = steps {
        let _ = std::fs::remove_file(&tmp);
        // the photo is still in its place, so the second name just given to it can go
        if kept_now && std::fs::read(&photo).is_ok_and(|b| b == now) {
            let _ = std::fs::remove_file(&backup);
        }
        done.undo_store(folder, file_name, kept);
        return Err(e);
    }
    Ok(done)
}

/// Replaces the photo file with `bytes`, keeping the untouched original first (only the first
/// time: a kept original is never replaced). Returns whether this was the first change.
pub fn install(folder: &Path, file_name: &str, bytes: &[u8]) -> Result<bool> {
    let _one = one_at_a_time();
    let photo = checked_path(folder, file_name)?;
    let now = std::fs::read(&photo).with_context(|| format!("read {}", photo.display()))?;
    replace(folder, file_name, &now, bytes)
}

/// `install` for a caller that holds the lock and made `bytes` from `now`, the photo's bytes.
/// Used by Adjust Date and Time and for tags and captions.
pub(crate) fn replace(folder: &Path, file_name: &str, now: &[u8], bytes: &[u8]) -> Result<bool> {
    let photo = checked_path(folder, file_name)?;
    let kept = store::look_up(folder, file_name, now)?;
    let filters = if kept.untouched || kept.whose == Whose::Other { String::new() } else { kept.entry.filters.clone() };
    let done = put(folder, file_name, now, &kept, bytes, filters, &photo)?;
    store::settle(folder, file_name);
    Ok(done.first)
}

/// Puts the original back (byte for byte) and forgets the saved edits. Returns false when the
/// photo was never saved. Removes the originals folder once it holds nothing else.
pub fn revert(folder: &Path, file_name: &str) -> Result<bool> {
    restore(folder, file_name, false)
}

/// Revert. With `keep_labels` the photo's present tags and caption go into the original again
/// (it then stays in the originals folder as well, untouched).
pub(crate) fn restore(folder: &Path, file_name: &str, keep_labels: bool) -> Result<bool> {
    let _one = one_at_a_time();
    let photo = checked_path(folder, file_name)?;
    if !store::has_backup(folder, file_name)? {
        return Ok(false);
    }
    let notes = sidecar::take(folder, &mut sidecar::read_checked(folder)?, file_name).unwrap_or_default();
    let now = match std::fs::read(&photo) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(), // nothing to replace
        Err(e) => return Err(e).with_context(|| format!("read {}", photo.display())),
    };
    let mut kept = store::look_up(folder, file_name, &now)?;
    let backup = backup_of(folder, file_name);
    let sure = kept.whose == Whose::Own;
    if now.is_empty() {
        kept.whose = Whose::Own;
    } else if kept.whose == Whose::Other {
        bail!("the original kept under the name {file_name} belongs to another picture, so nothing was changed; it is still in {}", backup.display());
    }
    let original = std::fs::read(&backup).with_context(|| format!("read {}", backup.display()))?;
    match store::original_state(folder, file_name, &kept, &original) {
        Original::Fine => {}
        Original::Changed if now.is_empty() => {}
        Original::Changed => kept.whose = Whose::Likely, // a copy of the photo is kept
        Original::Broken => {
            bail!("the kept original cannot be opened, so nothing was changed; it is in {}", backup.display())
        }
    }

    let mut to_notes = None;
    if keep_labels {
        let mut labels = tags::shown(&notes, &now);
        if !sure || kept.labels_in_doubt() {
            // what the photo lacks may have been left out by a program, not by the user
            labels = tags::union(labels, &tags::read(&original));
        }
        if !crate::embed::is_jpeg(&original) {
            to_notes = Some(labels);
        } else if labels != tags::read(&original) {
            match tags::write(&original, &labels) {
                Ok(new) => {
                    put(folder, file_name, &now, &kept, &new, String::new(), &backup)?;
                    store::settle(folder, file_name);
                    clear_notes(folder, file_name, true)?;
                    return Ok(true);
                }
                Err(_) => to_notes = Some(labels),
            }
        }
    }

    // before the photo is replaced, since it may be the only one that has them
    if let Some(l) = to_notes.filter(|l| *l != tags::shown(&notes, &original)) {
        sidecar::update(folder, file_name, |e| tags::put_in_notes(e, &l))?;
    }
    if kept.untouched {
        // the photo is the original already
        std::fs::remove_file(&backup).with_context(|| format!("remove {}", backup.display()))?;
    } else {
        if kept.whose == Whose::Likely {
            store::keep_older(folder, file_name)?;
        }
        // rename replaces the saved file in one step on the same disk
        store::take_place(&backup, &photo)?;
    }
    let dir = originals_dir(folder);
    let forgotten = store::set_entry(folder, file_name, Entry::default());
    clear_notes(folder, file_name, false)?;
    forgotten.context("the original is back, but the notes about it could not be removed")?;
    store::remove_if_empty(&dir);
    Ok(true)
}

fn clear_notes(folder: &Path, file_name: &str, labels: bool) -> Result<()> {
    sidecar::update(folder, file_name, |e| {
        e.filters.clear();
        if labels {
            tags::put_in_notes(e, &Labels::default());
        }
    })
    .context("the original is back, but the photo's notes could not be written")?;
    Ok(())
}

/// Save As: writes a picture to the file the user chose. A file already there is replaced only
/// after it, its own original and its notes have been put into the originals folder.
pub fn write_as(target: &Path, bytes: &[u8]) -> Result<()> {
    let _one = one_at_a_time();
    let folder = target.parent().context("no folder")?;
    let name = target.file_name().context("no file name")?.to_string_lossy().to_string();
    let there = match std::fs::symlink_metadata(target) {
        Ok(m) if m.is_file() => true,
        Ok(_) => bail!("{} is not a file", target.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("read {}", target.display())),
    };
    let tmp = write_beside(folder, &name, bytes, Times { created: None, modified: None })?;
    let mut aside = None;
    let mut original = None;
    let steps = (|| -> Result<()> {
        if there {
            store::keep_older(folder, &name)?;
            if store::has_backup(folder, &name)? {
                let now = std::fs::read(target).with_context(|| format!("read {}", target.display()))?;
                let kept = store::look_up(folder, &name, &now)?;
                original = Some((store::move_to_older(folder, &name)?, kept.entry));
            }
        }
        // the old picture's edits and tags are not about the new one
        aside = sidecar::set_aside(folder, &name)?;
        store::take_place(&tmp, target)
    })();
    if let Err(e) = steps {
        let _ = std::fs::remove_file(&tmp);
        if let Some(key) = aside {
            let _ = sidecar::update_all(folder, |m| {
                if let Some(n) = m.remove(&key) {
                    m.insert(name.clone(), n);
                }
            });
        }
        if let Some((older, entry)) = original {
            store::move_back(folder, &name, &older, &entry);
        }
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_waits_for_a_reader_that_holds_the_photo_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let original = photo(&dir, "a.jpg");
        install(&dir, "a.jpg", b"first").unwrap();
        // a reader that does not share deletion, as Windows' image decoder opens files
        let held = std::fs::OpenOptions::new().read(true).share_mode(1 /* FILE_SHARE_READ */).open(dir.join("a.jpg")).unwrap();
        std::fs::write(dir.join("b.jpg"), b"b").unwrap();
        assert_eq!(std::fs::rename(dir.join("a.jpg"), dir.join("x.jpg")).unwrap_err().raw_os_error(), Some(32), "the lock is real (source)");
        assert_eq!(std::fs::rename(dir.join("b.jpg"), dir.join("a.jpg")).unwrap_err().raw_os_error(), Some(5), "the lock is real (target)");
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(held);
        });
        install(&dir, "a.jpg", b"second").unwrap();
        t.join().unwrap();
        assert_eq!(std::fs::read(dir.join("a.jpg")).unwrap(), b"second");
        assert_eq!(std::fs::read(backup_of(&dir, "a.jpg")).unwrap(), original);
    }

    fn photo(dir: &Path, name: &str) -> Vec<u8> {
        let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([(x * 4) as u8, (y * 5) as u8, 90]));
        let bytes = crate::thumbs::encode_jpeg(&img, 90).unwrap();
        std::fs::write(dir.join(name), &bytes).unwrap();
        bytes
    }

    #[test]
    fn save_then_revert_restores_the_original_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("casapic-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let original = photo(&dir, "a.jpg");
        let other = photo(&dir, "b.jpg");
        sidecar::update(&dir, "a.jpg", |e| {
            e.star = true;
            e.filters = "bw=1;".into()
        })
        .unwrap();

        save(&dir, "a.jpg", 1, &recipe::parse("bw=1;")).unwrap();
        let saved = std::fs::read(dir.join("a.jpg")).unwrap();
        assert_ne!(saved, original, "the photo now carries the edit");
        let img = image::load_from_memory(&saved).unwrap().to_rgb8();
        assert!(img.pixels().all(|p| p[0].abs_diff(p[1]) <= 3 && p[1].abs_diff(p[2]) <= 3), "saved picture is black and white");
        assert_eq!(std::fs::read(backup_of(&dir, "a.jpg")).unwrap(), original, "backup is the untouched original");
        let side = sidecar::read(&dir);
        assert!(side["a.jpg"].star && side["a.jpg"].filters.is_empty(), "star kept, recipe now in the pixels");
        assert_eq!(sidecar::read(&dir.join(ORIGINALS))["a.jpg"].filters, "bw=1;");

        // a second save keeps the first original and records both edits
        save(&dir, "a.jpg", 1, &recipe::parse("sepia=1;")).unwrap();
        assert_eq!(std::fs::read(backup_of(&dir, "a.jpg")).unwrap(), original);
        assert_eq!(sidecar::read(&dir.join(ORIGINALS))["a.jpg"].filters, "bw=1;sepia=1;");

        assert!(revert(&dir, "a.jpg").unwrap());
        assert_eq!(std::fs::read(dir.join("a.jpg")).unwrap(), original, "Revert restores byte for byte");
        assert!(!dir.join(ORIGINALS).exists(), "empty originals folder removed");
        assert!(sidecar::read(&dir)["a.jpg"].star);
        assert!(!revert(&dir, "a.jpg").unwrap(), "nothing left to revert");
        assert_eq!(std::fs::read(dir.join("b.jpg")).unwrap(), other, "other photos untouched");
        let names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        assert!(!names.iter().any(|n| n.contains("casapic-save")), "no temporary files left: {names:?}");
        assert!(save(&dir, "a.jpg", 1, &[]).is_err(), "saving without edits is refused");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
