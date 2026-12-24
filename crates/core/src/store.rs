//! The hidden `.casapicoriginals` folder beside the photos: the untouched original of every
//! photo CasaPic changed, and whose original it is.
//!
//! An original stands there under its photo's name, but a name can pass to another picture (a
//! photo deleted or moved outside CasaPic, a camera counting from 1 again). So the folder's own
//! `.casapic.ini` also keeps a fingerprint of the file CasaPic wrote (`saved=`), and an original
//! belongs to the photo only when the photo still is that file. Originals kept by versions
//! before 0.1.2 have no fingerprint; there the two pictures are compared.
//!
//! What has to make room is moved to the `older` folder inside, never dropped.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::save::rename_retrying;
use crate::sidecar::{self, Entry};

pub const ORIGINALS: &str = ".casapicoriginals";
/// Inside `ORIGINALS`: originals of pictures that lost their name to another one, and photos
/// that were replaced without it being certain that CasaPic had made them.
pub const OLDER: &str = "older";

const SAVED: &str = "saved";
/// fingerprint of the original itself, to notice when it was damaged
const ORIGINAL: &str = "original";
/// Set on an original whose photo was saved before 0.1.2, when Save left out tags and caption.
const CHECK_LABELS: &str = "labels";

pub fn originals_dir(folder: &Path) -> PathBuf {
    folder.join(ORIGINALS)
}

/// Where the untouched original of `folder/file_name` is kept once it has been saved.
pub fn backup_of(folder: &Path, file_name: &str) -> PathBuf {
    originals_dir(folder).join(file_name)
}

/// Whether something usable is kept under the photo's name. An error when something else sits
/// there (a folder, an empty file): then neither Save nor Revert would be safe.
pub(crate) fn has_backup(folder: &Path, file_name: &str) -> Result<bool> {
    let backup = backup_of(folder, file_name);
    match std::fs::symlink_metadata(&backup) {
        Ok(m) if m.is_file() && m.len() > 0 => Ok(true),
        Ok(_) => bail!("{} is not a usable copy of the original photo; move it away first", backup.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("read {}", backup.display())),
    }
}

/// What the original kept under a photo's name is to the photo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Whose {
    /// nothing is kept
    Nobody,
    /// the photo is the file CasaPic wrote from this original, or still the original itself
    Own,
    /// the photo comes from this original, but holds something CasaPic did not write, or that
    /// cannot be ruled out: a copy of it is kept before it is replaced
    Likely,
    /// the photo is another picture
    Other,
}

pub(crate) struct Kept {
    pub whose: Whose,
    /// the original's notes
    pub entry: Entry,
    /// the photo is still the original, byte for byte
    pub untouched: bool,
}

/// The notes about the original kept under `name`.
fn entry_of(folder: &Path, name: &str) -> Result<Entry> {
    let dir = originals_dir(folder);
    Ok(sidecar::take(&dir, &mut sidecar::read_checked(&dir)?, name).unwrap_or_default())
}

/// Sets them (an empty entry: they go).
pub(crate) fn set_entry(folder: &Path, name: &str, entry: Entry) -> Result<()> {
    let dir = originals_dir(folder);
    sidecar::update_all(&dir, |m| {
        sidecar::take(&dir, m, name);
        m.insert(name.to_string(), entry);
    })
}

impl Kept {
    /// The photo was last written by a Save that may have left out its tags and caption.
    pub fn labels_in_doubt(&self) -> bool {
        self.entry.get(CHECK_LABELS) == "yes" || (self.entry.get(SAVED).is_empty() && !self.entry.filters.is_empty())
    }
}

/// `whole/picture`: the file, and for a JPEG its picture data alone, which stays the same when
/// another program changes only the text in the file.
fn fingerprint(file: &[u8]) -> String {
    let hash = |b: &[u8]| Sha256::digest(b)[..16].iter().map(|x| format!("{x:02x}")).collect::<String>();
    format!("{}/{}", hash(file), crate::tags::picture_data(file).map(hash).unwrap_or_default())
}

fn matches(saved: &str, photo: &[u8]) -> Whose {
    let now = fingerprint(photo);
    let (whole, picture) = now.split_once('/').expect("made above");
    let of = |p: &str, i: usize| p.split('/').nth(i).unwrap_or("").to_string();
    if saved.split(',').any(|p| of(p, 0) == whole) {
        Whose::Own
    } else if !picture.is_empty() && saved.split(',').any(|p| of(p, 1) == picture) {
        Whose::Likely
    } else {
        Whose::Other
    }
}

/// Finds out whose original is kept under the photo's name. `photo` = the photo's bytes.
pub(crate) fn look_up(folder: &Path, name: &str, photo: &[u8]) -> Result<Kept> {
    let entry = entry_of(folder, name)?;
    if !has_backup(folder, name)? {
        return Ok(Kept { whose: Whose::Nobody, entry: Entry::default(), untouched: false });
    }
    let backup = backup_of(folder, name);
    let original = std::fs::read(&backup).with_context(|| format!("read {}", backup.display()))?;
    if original == photo {
        return Ok(Kept { whose: Whose::Own, entry, untouched: true });
    }
    let path = folder.join(name);
    let saved = entry.get(SAVED);
    let mut whose = if !saved.is_empty() {
        matches(saved, photo)
    } else if same_picture(&path, photo, &backup, &original, &entry.filters) {
        Whose::Likely
    } else {
        Whose::Other
    };
    // a photo that was damaged on the disk is no other picture; its original is needed most now
    if whose == Whose::Other && !opens(&path, photo) {
        whose = Whose::Likely;
    }
    Ok(Kept { whose, entry, untouched: false })
}

/// Whether the original can go back, and whether the photo it replaces may then be let go.
#[derive(Debug, PartialEq)]
pub(crate) enum Original {
    /// as it was when it was put there, or without a record of that but readable
    Fine,
    /// no longer as it was, though it still opens: the photo may be the better picture
    Changed,
    Broken,
}

pub(crate) fn original_state(folder: &Path, name: &str, kept: &Kept, original: &[u8]) -> Original {
    let (backup, noted) = (backup_of(folder, name), kept.entry.get(ORIGINAL));
    if noted == fingerprint(original) {
        Original::Fine
    } else if noted.is_empty() {
        // kept by an earlier version, perhaps from a photo that never was quite in order; its
        // Revert keeps a copy of the photo in any case
        if crate::wic::decode(&backup, Some(64)).is_ok() { Original::Fine } else { Original::Broken }
    } else if opens(&backup, original) {
        Original::Changed
    } else {
        Original::Broken
    }
}

/// Whether the file holds a complete picture.
pub(crate) fn opens(path: &Path, file: &[u8]) -> bool {
    if crate::embed::is_jpeg(file) {
        // the end marker cannot occur inside the picture data, so a file cut short has none
        let ends = crate::tags::picture_data(file).is_some_and(|p| p.windows(2).any(|w| w == [0xFF, 0xD9]));
        if !ends {
            return false;
        }
    }
    crate::wic::decode(path, Some(64)).is_ok()
}

/// For an original without a fingerprint: whether the photo is this original, changed only in
/// its text, or edited as the notes say. Used only to choose between two ways that both keep
/// every picture, so a close look-alike does no harm.
fn same_picture(photo: &Path, photo_bytes: &[u8], original: &Path, original_bytes: &[u8], recipe: &str) -> bool {
    use crate::tags::picture_data;
    if picture_data(photo_bytes).is_some_and(|p| picture_data(original_bytes) == Some(p)) {
        return true;
    }
    if recipe.is_empty() {
        return false;
    }
    let turn = |p: &Path| crate::meta::read(p).map(|m| m.orientation.max(1)).unwrap_or(1);
    let look = |p: &Path, recipe: &str| -> Result<image::RgbImage> {
        let opt = crate::export::ExportOptions { max_edge: Some(512), quality: 95 };
        let jpeg = crate::export::render_picture(p, turn(p), &crate::recipe::parse(recipe), &opt)?;
        Ok(image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)?.to_rgb8())
    };
    let (Ok(a), Ok(b)) = (look(photo, ""), look(original, recipe)) else { return false };
    let shape = |i: &image::RgbImage| i.width() as f32 / i.height().max(1) as f32;
    if (shape(&a) / shape(&b) - 1.0).abs() > 0.03 {
        return false;
    }
    let small = |i: &image::RgbImage| image::imageops::resize(i, 64, 64, image::imageops::FilterType::Triangle);
    let (a, b) = (small(&a), small(&b));
    let sum: u32 = a.as_raw().iter().zip(b.as_raw()).map(|(x, y)| x.abs_diff(*y) as u32).sum();
    sum <= 8 * a.as_raw().len() as u32
}

/// Records, before the photo is replaced, that `new` comes from this original. The photo's
/// present state (`now`) stays on record until `settle`, so a stop in between leaves both known.
pub(crate) fn record(folder: &Path, name: &str, kept: &Kept, now: &[u8], new: &[u8], filters: String) -> Result<()> {
    let mut e = Entry { filters, ..Default::default() };
    if !kept.untouched && matches!(kept.whose, Whose::Own | Whose::Likely) {
        e.extra = kept.entry.extra.clone();
        if kept.labels_in_doubt() && !e.filters.is_empty() {
            e.set(CHECK_LABELS, "yes");
        } else {
            e.set(CHECK_LABELS, "");
        }
    }
    e.set(SAVED, &format!("{},{}", fingerprint(now), fingerprint(new)));
    if e.get(ORIGINAL).is_empty() {
        let backup = backup_of(folder, name);
        let original = std::fs::read(&backup).with_context(|| format!("read {}", backup.display()))?;
        if opens(&backup, &original) || original == now {
            e.set(ORIGINAL, &fingerprint(&original));
        }
    }
    set_entry(folder, name, e)
}

/// The photo has been replaced: only its present state stays on record.
pub(crate) fn settle(folder: &Path, name: &str) {
    // when this fails the record holds one state more, which is true as well
    if let Ok(mut e) = entry_of(folder, name) {
        let last = e.get(SAVED).rsplit(',').next().unwrap_or("").to_string();
        e.set(SAVED, &last);
        let _ = set_entry(folder, name, e);
    }
}

pub(crate) fn make_dir(folder: &Path) -> Result<PathBuf> {
    let dir = originals_dir(folder);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    sidecar::set_hidden(&dir, true);
    Ok(dir)
}

pub(crate) fn remove_if_empty(dir: &Path) {
    if std::fs::read_dir(dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
        sidecar::set_hidden(dir, false);
        let _ = std::fs::remove_dir(dir);
    }
}

/// Keeps the file `from` also as `to`, which must be free: a second name for the same data
/// where the disk can do that, else a copy.
pub(crate) fn keep_as(from: &Path, to: &Path) -> Result<()> {
    if to.symlink_metadata().is_ok() {
        bail!("{} already exists", to.display());
    }
    if std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    copy_whole(from, to)
}

/// Gives the finished file `from` the photo's name in one step. Windows does not replace a
/// write-protected file, so the protection is taken off for that moment.
pub(crate) fn take_place(from: &Path, photo: &Path) -> Result<()> {
    let protect = |on: bool| {
        if let Ok(m) = std::fs::metadata(photo) {
            let mut p = m.permissions();
            p.set_readonly(on);
            let _ = std::fs::set_permissions(photo, p);
        }
    };
    let protected = std::fs::metadata(photo).is_ok_and(|m| m.permissions().readonly());
    if protected {
        protect(false);
    }
    let done = rename_retrying(from, photo);
    if protected {
        protect(true);
    }
    done.with_context(|| format!("replace {}", photo.display()))
}

/// Copies a file so that `to` is either complete or not there.
pub(crate) fn copy_whole(from: &Path, to: &Path) -> Result<()> {
    let part = to.with_file_name(format!(".{}.casapic-copy", to.file_name().unwrap_or_default().to_string_lossy()));
    let done = (|| -> Result<()> {
        let n = std::fs::copy(from, &part)?;
        if n != std::fs::metadata(from)?.len() || n != std::fs::metadata(&part)?.len() {
            bail!("the copy is not complete");
        }
        if to.symlink_metadata().is_ok() {
            bail!("{} already exists", to.display());
        }
        Ok(rename_retrying(&part, to)?)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done.with_context(|| format!("copy {} to {}", from.display(), to.display()))
}

/// Keeps a copy of a photo that is about to be replaced. Returns where.
pub(crate) fn keep_older(folder: &Path, name: &str) -> Result<PathBuf> {
    let dir = make_dir(folder)?.join(OLDER);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let to = dir.join(crate::files::free_name(&dir, name));
    keep_as(&folder.join(name), &to)?;
    Ok(to)
}

/// Moves the original kept under `name`, with its notes, out of the way of another picture.
pub(crate) fn move_to_older(folder: &Path, name: &str) -> Result<PathBuf> {
    let store = originals_dir(folder);
    let dir = store.join(OLDER);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let to_name = crate::files::free_name(&dir, name);
    let entry = entry_of(folder, name)?;
    sidecar::update(&dir, &to_name, |e| *e = entry)?;
    let to = dir.join(&to_name);
    if let Err(e) = rename_retrying(&backup_of(folder, name), &to) {
        let _ = sidecar::update(&dir, &to_name, |e| *e = Entry::default());
        return Err(e).with_context(|| format!("move {} to {}", backup_of(folder, name).display(), to.display()));
    }
    // left behind they would do no harm: without an original they are not used
    let _ = set_entry(folder, name, Entry::default());
    Ok(to)
}

/// Undoes `move_to_older`, as far as possible.
pub(crate) fn move_back(folder: &Path, name: &str, older: &Path, entry: &Entry) {
    if has_backup(folder, name).is_ok_and(|b| !b) && rename_retrying(older, &backup_of(folder, name)).is_ok() {
        // its notes stay where they are until they are back as well
        if set_entry(folder, name, entry.clone()).is_ok()
            && let (Some(dir), Some(n)) = (older.parent(), older.file_name()) {
            let _ = sidecar::update(dir, &n.to_string_lossy(), |e| *e = Entry::default());
            remove_if_empty(dir);
        }
    }
}
