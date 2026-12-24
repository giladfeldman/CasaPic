//! Photo and folder file actions: Rename, Delete (to the Windows Recycle Bin), Move and Copy.
//!
//! A photo is more than its file: its `.casapic.ini` entry (star, edits, caption) and, once it
//! has been saved, its untouched original in `.casapicoriginals` with that folder's own entry.
//! Every action here carries all of these together, so a photo never loses its edits or its
//! original by being renamed, moved or copied.
//!
//! Names never collide: a photo arriving where its name is taken becomes `name-001.jpg`,
//! `name-002.jpg`, ... (Picasa's names, the same rule as Export). Nothing is ever overwritten.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::save::{ORIGINALS, backup_of};
use crate::sidecar;
use crate::store::{self, Whose, remove_if_empty};

/// A name for `file_name` that is free in `dir`: the name itself, else `stem-1.ext`, ...
pub fn free_name(dir: &Path, file_name: &str) -> String {
    if !dir.join(file_name).exists() {
        return file_name.to_string();
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
    let n = crate::paths::numbered_name(dir, &stem, &ext);
    let name = n.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    // a name without an extension gets no trailing dot
    if ext.is_empty() { name.trim_end_matches('.').to_string() } else { name }
}

/// `free_name` for a photo: also free among the kept originals, where a photo deleted outside
/// CasaPic can have left one behind.
fn free_photo_name(dir: &Path, file_name: &str) -> String {
    let free = |n: &String| !dir.join(n).exists() && !backup_of(dir, n).exists();
    let first = free_name(dir, file_name);
    if free(&first) {
        return first;
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..).map(|n| format!("{stem}-{n:03}{ext}")).find(free).expect("a free name")
}

/// Checks a name typed by the user for a file or folder (no path, nothing Windows refuses).
pub fn check_name(name: &str) -> Result<()> {
    let n = name.trim();
    if n.is_empty() || n == "." || n == ".." {
        bail!("the name is empty");
    }
    if let Some(c) = n.chars().find(|c| r#"\/:*?"<>|"#.contains(*c) || c.is_control()) {
        bail!("a name cannot contain {c:?}");
    }
    if n.ends_with('.') || n.ends_with(' ') {
        bail!("a name cannot end with a dot or a space");
    }
    Ok(())
}

/// Copies or moves a file; a move to another disk becomes copy-then-remove.
fn place(src: &Path, dst: &Path, keep_source: bool) -> Result<()> {
    if keep_source {
        return store::copy_whole(src, dst);
    }
    if crate::save::rename_retrying(src, dst).is_ok() {
        return Ok(());
    }
    store::copy_whole(src, dst)?;
    if let Err(e) = std::fs::remove_file(src) {
        let _ = std::fs::remove_file(dst);
        return Err(e).with_context(|| format!("remove {} after copying it", src.display()));
    }
    Ok(())
}

/// Whether an original kept under the photo's name goes with the photo: one that belongs to
/// another picture stays where it is.
fn has_own_original(dir: &Path, name: &str) -> Result<bool> {
    let backup = backup_of(dir, name);
    match backup.symlink_metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => bail!("{} is not a copy of the original photo; move it away first", backup.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("read {}", backup.display())),
    }
    let photo = dir.join(name);
    let now = std::fs::read(&photo).with_context(|| format!("read {}", photo.display()))?;
    Ok(store::look_up(dir, name, &now)?.whose != Whose::Other)
}

/// Moves (or copies) a photo with its sidecar entry and saved original to `to_dir/to_name`.
/// The caller makes sure `to_name` is free. When a step fails, the steps before it are undone:
/// the photo, its original and its entry are then all where they were.
fn carry(from_dir: &Path, name: &str, to_dir: &Path, to_name: &str, keep_source: bool) -> Result<()> {
    let (src, dst) = (from_dir.join(name), to_dir.join(to_name));
    let (backup, kept) = (backup_of(from_dir, name), backup_of(to_dir, to_name));
    for taken in [&dst, &kept] {
        if taken.symlink_metadata().is_ok() {
            bail!("{} already exists", taken.display());
        }
    }
    let odir = to_dir.join(ORIGINALS);
    let has_backup = has_own_original(from_dir, name)?;

    // everything is read, and the new entries written, before a file moves
    let from_all = sidecar::read_checked(from_dir)?;
    let key = sidecar::key_of(from_dir, &from_all, name).unwrap_or_else(|| name.to_string());
    let entry = from_all.get(&key).cloned().unwrap_or_default();
    // a copy of each album the photo is in goes along (Picasa keeps one per folder)
    let sections = crate::albums::sections_for(&from_all, &entry);
    // notes already there under this name, of a photo that is away: they are kept under another
    // name, and are back in place if a step fails
    let mut to_all = sidecar::read_checked(to_dir)?;
    // (a change of capitals passes through a third name, so these are never the photo's own)
    let prior = to_all.remove(to_name);
    let prior_key = sidecar::older_key(&to_all, to_name);
    let kept_entry = sidecar::take(&from_dir.join(ORIGINALS), &mut sidecar::read_checked(&from_dir.join(ORIGINALS))?, name).unwrap_or_default();

    let undo_entries = || {
        if has_backup && odir.is_dir() {
            let _ = sidecar::update(&odir, to_name, |e| *e = Default::default());
            remove_if_empty(&odir);
        }
        let _ = sidecar::update_all(to_dir, |m| {
            match &prior {
                Some(e) => {
                    m.remove(&prior_key);
                    m.insert(to_name.to_string(), e.clone())
                }
                None => m.remove(to_name),
            };
            crate::albums::tidy(m);
        });
    };
    let put = || -> Result<()> {
        if has_backup {
            std::fs::create_dir_all(&odir).with_context(|| format!("create {}", odir.display()))?;
            sidecar::set_hidden(&odir, true);
            sidecar::update(&odir, to_name, |e| *e = kept_entry)?;
        }
        sidecar::update_all(to_dir, |m| {
            for (k, e) in sections {
                m.entry(k).or_insert(e);
            }
            if let Some(p) = &prior {
                m.insert(prior_key.clone(), p.clone());
            }
            m.insert(to_name.to_string(), entry);
        })?;
        place(&src, &dst, keep_source)?;
        if has_backup && let Err(e) = place(&backup, &kept, keep_source) {
            if keep_source {
                let _ = std::fs::remove_file(&dst);
            } else {
                place(&dst, &src, false).with_context(|| format!("{e:#}; and the photo stayed at {}", dst.display()))?;
            }
            return Err(e);
        }
        Ok(())
    };
    if let Err(e) = put() {
        // the entry stays with the photo in the one case where it could not be moved back
        if !dst.exists() {
            undo_entries();
        }
        return Err(e);
    }

    if !keep_source {
        if has_backup {
            store::set_entry(from_dir, name, Default::default())?;
            remove_if_empty(&from_dir.join(ORIGINALS));
        }
        sidecar::update_all(from_dir, |m| {
            m.remove(&key);
            crate::albums::tidy(m);
        })?;
    }
    Ok(())
}

/// Renames a photo in its folder. The extension is kept when the new name leaves it out.
/// Returns the new file name.
pub fn rename_photo(dir: &Path, name: &str, new_name: &str) -> Result<String> {
    check_name(new_name)?;
    let _one = crate::save::one_at_a_time();
    let mut new_name = new_name.trim().to_string();
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase());
    let new_ext = Path::new(&new_name).extension().map(|e| e.to_string_lossy().to_lowercase());
    if let Some(ext) = ext
        && new_ext.as_deref() != Some(ext.as_str())
    {
        new_name = format!("{new_name}.{}", Path::new(name).extension().unwrap().to_string_lossy());
    }
    if new_name == name {
        return Ok(new_name);
    }
    // a change of case only ("img.jpg" -> "IMG.jpg") is the same file on Windows
    if new_name.eq_ignore_ascii_case(name) {
        let tmp = format!(".{name}.casapic-rename");
        carry(dir, name, dir, &tmp, false)?;
        if let Err(e) = carry(dir, &tmp, dir, &new_name, false) {
            carry(dir, &tmp, dir, name, false).with_context(|| format!("{e:#}; and the photo is now called {tmp}"))?;
            return Err(e);
        }
        return Ok(new_name);
    }
    if dir.join(&new_name).exists() {
        bail!("there is already a file called {new_name} in this folder");
    }
    carry(dir, name, dir, &new_name, false)?;
    Ok(new_name)
}

/// Moves or copies a photo into another folder. Returns its name there (made free if needed).
pub fn transfer_photo(dir: &Path, name: &str, to_dir: &Path, copy: bool) -> Result<String> {
    if !to_dir.is_dir() {
        bail!("not a folder: {}", to_dir.display());
    }
    let same = dir.canonicalize().ok() == to_dir.canonicalize().ok();
    if same && !copy {
        return Ok(name.to_string());
    }
    let _one = crate::save::one_at_a_time();
    let to_name = free_photo_name(to_dir, name);
    carry(dir, name, to_dir, &to_name, copy)?;
    Ok(to_name)
}

/// Sends a photo to the Windows Recycle Bin, with its saved original; its sidecar entry goes.
pub fn delete_photo(dir: &Path, name: &str) -> Result<()> {
    delete_photo_with(dir, name, |p| Ok(trash::delete(p)?))
}

/// `delete_photo` with the step that takes one file away.
fn delete_photo_with(dir: &Path, name: &str, bin: impl Fn(&Path) -> Result<()>) -> Result<()> {
    let _one = crate::save::one_at_a_time();
    let photo = dir.join(name);
    let backup = backup_of(dir, name);
    // nothing usable at the original's place is no reason to refuse; an original that cannot be
    // read is
    let odd = backup.symlink_metadata().is_ok_and(|m| !m.is_file());
    let with_original = !odd && has_own_original(dir, name)?;
    let key = sidecar::key_of(dir, &sidecar::read_checked(dir)?, name).unwrap_or_else(|| name.to_string());
    bin(&photo).with_context(|| format!("move {} to the Recycle Bin", photo.display()))?;
    if with_original {
        bin(&backup).with_context(|| format!("move {} to the Recycle Bin", backup.display()))?;
        store::set_entry(dir, name, Default::default())?;
        remove_if_empty(&dir.join(ORIGINALS));
    }
    sidecar::update_all(dir, |m| {
        m.remove(&key);
        crate::albums::tidy(m);
    })?;
    Ok(())
}

/// Sends a whole folder (with everything in it) to the Recycle Bin.
pub fn delete_folder(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        bail!("not a folder: {}", dir.display());
    }
    trash::delete(dir).with_context(|| format!("move {} to the Recycle Bin", dir.display()))
}

/// Renames a folder in place. Returns the new path.
pub fn rename_folder(dir: &Path, new_name: &str) -> Result<PathBuf> {
    check_name(new_name)?;
    let parent = dir.parent().context("a drive cannot be renamed")?;
    let to = parent.join(new_name.trim());
    if to.exists() && !to.to_string_lossy().eq_ignore_ascii_case(&dir.to_string_lossy()) {
        bail!("there is already a folder called {}", new_name.trim());
    }
    std::fs::rename(dir, &to).with_context(|| format!("rename {}", dir.display()))?;
    Ok(to)
}

/// Moves a folder (with everything in it) into another folder. Returns its new path.
pub fn move_folder(dir: &Path, into: &Path) -> Result<PathBuf> {
    let name = dir.file_name().context("a drive cannot be moved")?;
    let to = into.join(name);
    if to.exists() {
        bail!("{} already has a folder called {}", into.display(), name.to_string_lossy());
    }
    if into.canonicalize()?.starts_with(dir.canonicalize()?) {
        bail!("a folder cannot be moved into itself");
    }
    match std::fs::rename(dir, &to) {
        Ok(()) => Ok(to),
        // ERROR_NOT_SAME_DEVICE: another disk, where a folder cannot simply be renamed
        Err(e) if e.raw_os_error() == Some(17) => {
            move_by_copy(dir, &to)?;
            Ok(to)
        }
        Err(e) => Err(e).with_context(|| format!("move {} into {}", dir.display(), into.display())),
    }
}

/// Moves a folder to another disk: copies everything (hidden files such as `.casapic.ini` and
/// kept originals included), checks that every file arrived whole, and only then sends the old
/// folder to the Recycle Bin, so a failure part-way never loses anything. A failed copy is
/// removed again and the old folder is left as it was.
pub fn move_by_copy(dir: &Path, to: &Path) -> Result<()> {
    fn copy_tree(from: &Path, to: &Path) -> Result<()> {
        std::fs::create_dir(to).with_context(|| format!("create {}", to.display()))?;
        for e in std::fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
            let e = e?;
            let (src, dst) = (e.path(), to.join(e.file_name()));
            if e.file_type()?.is_dir() {
                copy_tree(&src, &dst)?;
            } else {
                std::fs::copy(&src, &dst).with_context(|| format!("copy {}", src.display()))?;
            }
        }
        Ok(())
    }
    /// every file of `from` is in `to` with the same size
    fn same_tree(from: &Path, to: &Path) -> Result<()> {
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let dst = to.join(e.file_name());
            if e.file_type()?.is_dir() {
                same_tree(&e.path(), &dst)?;
            } else if std::fs::metadata(&dst).map(|m| m.len()).ok() != Some(e.metadata()?.len()) {
                bail!("{} did not copy whole", e.path().display());
            }
        }
        Ok(())
    }
    if to.exists() {
        bail!("{} already exists", to.display());
    }
    if let Err(e) = copy_tree(dir, to).and_then(|_| same_tree(dir, to)) {
        let _ = std::fs::remove_dir_all(to);
        return Err(e.context(format!("move {} to {} (nothing was changed)", dir.display(), to.display())));
    }
    trash::delete(dir).with_context(|| format!("the folder was copied to {}, but the old one could not go to the Recycle Bin", to.display()))
}

/// Makes a new, empty folder.
pub fn new_folder(parent: &Path, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    let to = parent.join(name.trim());
    if to.exists() {
        bail!("there is already a folder called {}", name.trim());
    }
    std::fs::create_dir(&to).with_context(|| format!("create {}", to.display()))?;
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_by_copy_keeps_everything_and_bins_the_old_folder() {
        let (_t, a, b) = setup();
        let trip = a.join("Trip");
        std::fs::create_dir_all(trip.join("day 2")).unwrap();
        saved_photo(&trip, "p.jpg");
        std::fs::write(trip.join("day 2").join("q.jpg"), vec![7u8; 100_000]).unwrap();
        let to = b.join("Trip");
        move_by_copy(&trip, &to).unwrap();
        assert!(!trip.exists(), "the old folder went to the Recycle Bin");
        assert_eq!(std::fs::read(to.join("p.jpg")).unwrap(), b"edited picture");
        assert_eq!(std::fs::read(to.join(ORIGINALS).join("p.jpg")).unwrap(), b"untouched original", "kept originals come along");
        assert!(sidecar::read(&to)["p.jpg"].star, "stars and edits come along");
        assert_eq!(std::fs::read(to.join("day 2").join("q.jpg")).unwrap().len(), 100_000);
        // a folder already there: nothing happens
        std::fs::create_dir_all(a.join("Other")).unwrap();
        std::fs::create_dir_all(b.join("Other")).unwrap();
        assert!(move_by_copy(&a.join("Other"), &b.join("Other")).is_err());
        assert!(a.join("Other").is_dir());
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        let b = t.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        (t, a, b)
    }

    /// a photo with a star, an edit and a saved original (as Save leaves it)
    fn saved_photo(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"edited picture").unwrap();
        let odir = dir.join(ORIGINALS);
        std::fs::create_dir_all(&odir).unwrap();
        std::fs::write(odir.join(name), b"untouched original").unwrap();
        sidecar::update(&odir, name, |e| e.filters = "bw=1;".into()).unwrap();
        sidecar::update(dir, name, |e| {
            e.star = true;
            e.filters = "sepia=1;".into();
        })
        .unwrap();
    }

    fn assert_carried(dir: &Path, name: &str) {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"edited picture");
        assert_eq!(std::fs::read(dir.join(ORIGINALS).join(name)).unwrap(), b"untouched original");
        let e = sidecar::read(dir).remove(name).unwrap();
        assert!(e.star);
        assert_eq!(e.filters, "sepia=1;");
        assert_eq!(sidecar::read(&dir.join(ORIGINALS)).remove(name).unwrap().filters, "bw=1;");
    }

    #[test]
    fn rename_carries_star_edits_and_original() {
        let (_t, a, _) = setup();
        saved_photo(&a, "x.jpg");
        assert_eq!(rename_photo(&a, "x.jpg", "beach").unwrap(), "beach.jpg", "extension kept");
        assert_carried(&a, "beach.jpg");
        assert!(!a.join("x.jpg").exists());
        assert!(!sidecar::read(&a).contains_key("x.jpg"));
        assert_eq!(rename_photo(&a, "beach.jpg", "Beach.jpg").unwrap(), "Beach.jpg", "case-only rename");
        assert_carried(&a, "Beach.jpg");
        std::fs::write(a.join("other.jpg"), b"o").unwrap();
        assert!(rename_photo(&a, "Beach.jpg", "other.jpg").is_err(), "never overwrites");
        assert!(rename_photo(&a, "Beach.jpg", "a/b").is_err());
    }

    #[test]
    fn move_and_copy_carry_everything_and_never_overwrite() {
        let (_t, a, b) = setup();
        saved_photo(&a, "x.jpg");
        std::fs::write(b.join("x.jpg"), b"someone else").unwrap();
        let n = transfer_photo(&a, "x.jpg", &b, true).unwrap();
        assert_eq!(n, "x-001.jpg");
        assert_carried(&b, "x-001.jpg");
        assert_carried(&a, "x.jpg");
        assert_eq!(std::fs::read(b.join("x.jpg")).unwrap(), b"someone else");

        let n = transfer_photo(&a, "x.jpg", &b, false).unwrap();
        assert_eq!(n, "x-002.jpg");
        assert_carried(&b, "x-002.jpg");
        assert!(!a.join("x.jpg").exists());
        assert!(!a.join(ORIGINALS).exists(), "the empty originals folder goes");
        assert!(!sidecar::path_for(&a).exists(), "the empty sidecar goes");
    }

    #[test]
    fn folder_actions() {
        let (_t, a, b) = setup();
        std::fs::write(a.join("p.jpg"), b"p").unwrap();
        let n = new_folder(&a, "Sub").unwrap();
        assert!(n.is_dir());
        assert!(new_folder(&a, "Sub").is_err());
        let r = rename_folder(&n, "Renamed").unwrap();
        assert!(r.is_dir() && !n.exists());
        let m = move_folder(&r, &b).unwrap();
        assert_eq!(m, b.join("Renamed"));
        assert!(move_folder(&b, &m).is_err(), "not into itself");
    }

    #[test]
    fn delete_takes_its_own_original_and_leaves_another_pictures() {
        for other in [false, true] {
            let (_t, a, b) = setup();
            std::fs::write(a.join("x.jpg"), b"first picture").unwrap();
            sidecar::update(&a, "x.jpg", |e| e.star = true).unwrap();
            crate::save::install(&a, "x.jpg", b"first picture, changed").unwrap();
            if other {
                // a complete other picture under the same name
                let img = image::RgbImage::from_pixel(16, 16, image::Rgb([9, 9, 200]));
                std::fs::write(a.join("x.jpg"), crate::thumbs::encode_jpeg(&img, 90).unwrap()).unwrap();
            }
            let n = std::cell::Cell::new(0);
            delete_photo_with(&a, "x.jpg", |p| {
                n.set(n.get() + 1);
                Ok(std::fs::rename(p, b.join(n.get().to_string()))?)
            })
            .unwrap();
            assert_eq!(n.get(), if other { 1 } else { 2 });
            assert!(!a.join("x.jpg").exists() && !sidecar::read(&a).contains_key("x.jpg"));
            assert_eq!(backup_of(&a, "x.jpg").exists(), other);
        }
    }

    /// Delete really goes to the Recycle Bin: the file can be restored from there byte for byte.
    #[test]
    fn delete_goes_to_the_recycle_bin_and_can_be_restored() {
        let (_t, a, _) = setup();
        let name = format!("casapic-test-{}.jpg", std::process::id());
        std::fs::write(a.join(&name), b"restore me").unwrap();
        sidecar::update(&a, &name, |e| e.star = true).unwrap();
        // as in the app: the image decoder has already set this thread's COM mode
        let _ = crate::wic::dimensions(&a.join(&name));
        delete_photo(&a, &name).unwrap();
        assert!(!a.join(&name).exists());
        assert!(!sidecar::read(&a).contains_key(&name));
        let items: Vec<_> = trash::os_limited::list().unwrap().into_iter().filter(|i| i.name == name.as_str()).collect();
        assert_eq!(items.len(), 1, "in the Recycle Bin");
        trash::os_limited::restore_all(items).unwrap();
        assert_eq!(std::fs::read(a.join(&name)).unwrap(), b"restore me");
    }
}
