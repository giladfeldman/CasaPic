//! Save As over a file that is already there.

use casapic_core::save::{ORIGINALS, install, is_saved, revert, write_as};
use casapic_core::{sidecar, thumbs};

fn jpeg(c: u8) -> Vec<u8> {
    thumbs::encode_jpeg(&image::RgbImage::from_pixel(32, 24, image::Rgb([c, 90, 200 - c])), 90).unwrap()
}

#[test]
fn the_photo_replaced_by_save_as_is_kept_with_its_original_and_notes() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("a.jpg");
    std::fs::write(&t, jpeg(10)).unwrap();
    install(d.path(), "a.jpg", &jpeg(100)).unwrap();
    sidecar::update(d.path(), "a.jpg", |e| e.filters = "bw=1;".into()).unwrap();
    write_as(&t, &jpeg(180)).unwrap();
    assert_eq!(std::fs::read(&t).unwrap(), jpeg(180));
    let older: Vec<Vec<u8>> = std::fs::read_dir(d.path().join(ORIGINALS).join("older")).unwrap().map(|e| std::fs::read(e.unwrap().path()).unwrap()).collect();
    assert!(older.contains(&jpeg(10)) && older.contains(&jpeg(100)), "the photo and its original");
    assert!(!is_saved(d.path(), "a.jpg"));
    let notes = sidecar::read(d.path());
    assert!(!notes.contains_key("a.jpg"), "the old edits are not put on the new picture");
    assert!(notes.values().any(|e| e.filters == "bw=1;"), "but they are kept");
}

#[test]
fn save_as_to_a_new_name_or_a_held_file() {
    use std::os::windows::fs::OpenOptionsExt;
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("n.jpg");
    write_as(&t, &jpeg(10)).unwrap();
    assert_eq!(std::fs::read(&t).unwrap(), jpeg(10));
    assert!(!d.path().join(ORIGINALS).exists());
    sidecar::update(d.path(), "n.jpg", |e| e.star = true).unwrap();
    let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&t).unwrap();
    assert!(write_as(&t, &jpeg(100)).is_err());
    drop(held);
    assert_eq!(std::fs::read(&t).unwrap(), jpeg(10));
    assert!(sidecar::read(d.path())["n.jpg"].star);
    // the photo there has an original of its own: that stays its own when the step fails
    install(d.path(), "n.jpg", &jpeg(60)).unwrap();
    let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&t).unwrap();
    assert!(write_as(&t, &jpeg(100)).is_err());
    drop(held);
    assert!(is_saved(d.path(), "n.jpg"));
    assert!(revert(d.path(), "n.jpg").unwrap());
    assert_eq!(std::fs::read(&t).unwrap(), jpeg(10));
    assert!(write_as(d.path(), b"x").is_err(), "not over a folder");
}
