//! Files that are damaged, held by another program, or made by someone else: CasaPic may refuse
//! them, but it must not lose the user's work, change files elsewhere, stop or hang.

use std::path::Path;
use std::time::{Duration, Instant};

use casapic_core::render::{self, Img};
use casapic_core::save::{ORIGINALS, backup_of, is_saved};
use casapic_core::{db::Db, dates, export, files, picasa, recipe, save, scan, settings, sidecar};

fn jpeg() -> Vec<u8> {
    let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([(x * 4) as u8, (y * 5) as u8, 90]));
    casapic_core::thumbs::encode_jpeg(&img, 90).unwrap()
}

fn photo(dir: &Path, name: &str) -> Vec<u8> {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), jpeg()).unwrap();
    jpeg()
}

#[test]
fn a_sidecar_that_cannot_be_read_is_never_replaced() {
    let d = tempfile::tempdir().unwrap();
    let ini = sidecar::path_for(d.path());
    let mut bytes = b"[a.jpg]\r\nstar=yes\r\nfilters=bw=1;\r\n[b.jpg]\r\ncaption=caf".to_vec();
    bytes.push(0xE9); // a letter in an old encoding
    std::fs::write(&ini, &bytes).unwrap();
    assert!(sidecar::update(d.path(), "b.jpg", |e| e.star = true).is_err());
    assert!(sidecar::update_all(d.path(), |m| m.clear()).is_err());
    assert_eq!(std::fs::read(&ini).unwrap(), bytes);
}

#[test]
fn changes_side_by_side_all_arrive() {
    let d = tempfile::tempdir().unwrap();
    std::thread::scope(|s| {
        for t in 0..4 {
            let dir = d.path().to_path_buf();
            s.spawn(move || {
                for i in 0..10 {
                    let _ = sidecar::update(&dir, &format!("{t}-{i}.jpg"), |e| e.star = true);
                }
            });
        }
    });
    assert_eq!(sidecar::read(d.path()).len(), 40);
}

#[test]
fn an_unreadable_sidecar_does_not_empty_the_index() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("pics");
    photo(&dir, "a.jpg");
    sidecar::update(&dir, "a.jpg", |e| e.star = true).unwrap();
    let db = Db::open(&d.path().join("index.db")).unwrap();
    let root = dir.to_string_lossy().to_string();
    let id = scan::scan_folder(&db, &dir, &root).unwrap().unwrap().1[0];
    assert!(db.photo(id).unwrap().unwrap().star);
    std::fs::write(sidecar::path_for(&dir), [b'[', 0xE9]).unwrap();
    scan::scan_folder(&db, &dir, &root).unwrap();
    assert!(db.photo(id).unwrap().unwrap().star);
}

#[test]
fn a_caption_in_the_sidecar_leaves_the_tags_in_the_file_alone() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("pics");
    photo(&dir, "a.jpg");
    casapic_core::tags::change(&dir, "a.jpg", |l| l.tags.push("beach".into())).unwrap();
    sidecar::update(&dir, "a.jpg", |e| e.set("caption", "Summer")).unwrap();
    let db = Db::open(&d.path().join("index.db")).unwrap();
    let id = scan::scan_folder(&db, &dir, &dir.to_string_lossy()).unwrap().unwrap().1[0];
    let p = db.photo(id).unwrap().unwrap();
    assert_eq!(p.caption, "Summer");
    assert_eq!(p.tags, ["beach"]);
}

#[test]
fn save_refuses_when_the_place_of_the_original_is_taken() {
    let ops = recipe::parse("bw=1;");
    for as_folder in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let before = photo(d.path(), "a.jpg");
        let kept = backup_of(d.path(), "a.jpg");
        std::fs::create_dir_all(if as_folder { &kept } else { kept.parent().unwrap() }).unwrap();
        if !as_folder {
            std::fs::write(&kept, b"").unwrap();
        }
        assert!(save::save(d.path(), "a.jpg", 1, &ops).is_err());
        assert!(save::revert(d.path(), "a.jpg").is_err(), "an empty file is no original to go back to");
        assert_eq!(std::fs::read(d.path().join("a.jpg")).unwrap(), before);
        assert!(!is_saved(d.path(), "a.jpg"));
    }
}

#[test]
fn save_leaves_the_photo_alone_when_its_notes_cannot_be_read() {
    let d = tempfile::tempdir().unwrap();
    let before = photo(d.path(), "a.jpg");
    std::fs::write(sidecar::path_for(d.path()), [b'[', 0xE9]).unwrap();
    assert!(save::save(d.path(), "a.jpg", 1, &recipe::parse("bw=1;")).is_err());
    assert_eq!(std::fs::read(d.path().join("a.jpg")).unwrap(), before);
    assert!(!is_saved(d.path(), "a.jpg"));
}

#[test]
fn only_files_of_the_folder_itself_are_imported() {
    let d = tempfile::tempdir().unwrap();
    photo(d.path(), "a.jpg");
    let below = photo(&d.path().join("sub"), "b.jpg");
    std::fs::write(d.path().join(".picasa.ini"), "[a.jpg]\r\ncaption=ok\r\n[sub\\b.jpg]\r\ncaption=x\r\n").unwrap();
    let names: Vec<String> = picasa::read_folder(d.path()).unwrap().photos.into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["a.jpg"]);
    assert!(save::install(d.path(), "sub\\b.jpg", b"new").is_err());
    assert_eq!(std::fs::read(d.path().join("sub").join("b.jpg")).unwrap(), below);
}

/// A folder that may not be opened keeps its place in the index; a deleted one beside it goes.
#[test]
fn one_closed_folder_does_not_stop_the_index_from_forgetting_deleted_ones() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("pics");
    let (closed, gone) = (root.join("closed"), root.join("gone"));
    photo(&root, "r.jpg");
    photo(&closed.join("below"), "a.jpg");
    photo(&gone, "b.jpg");
    let db = Db::open(&d.path().join("index.db")).unwrap();
    let mut s = settings::Settings::default();
    s.set(&root, Some(settings::Scan::Always));
    scan::scan_start(&db, &root, &s).unwrap();
    let known = |p: &Path| db.folder_id(&p.to_string_lossy()).unwrap().is_some();
    assert!(known(&closed.join("below")) && known(&gone));

    std::fs::remove_dir_all(&gone).unwrap();
    let acl = |args: &[&str]| {
        let done = std::process::Command::new("icacls").arg(&closed).args(args).output().unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    acl(&["/deny", "*S-1-1-0:(RD)"]);
    let blocked = std::fs::read_dir(&closed).is_err();
    let scanned = scan::scan_start(&db, &root, &s);
    acl(&["/remove:d", "*S-1-1-0"]);
    scanned.unwrap();
    assert!(blocked, "the folder has to be closed for this test to say anything");
    assert!(known(&closed.join("below")));
    assert!(!known(&gone));
}

#[test]
fn a_change_of_case_that_cannot_finish_leaves_the_name() {
    let d = tempfile::tempdir().unwrap();
    let before = photo(d.path(), "img.jpg");
    std::fs::create_dir_all(backup_of(d.path(), "img.jpg")).unwrap(); // a folder in its place
    assert!(files::rename_photo(d.path(), "img.jpg", "IMG.jpg").is_err());
    assert_eq!(std::fs::read(d.path().join("img.jpg")).unwrap(), before);
}

#[test]
fn a_move_that_fails_keeps_the_notes_of_an_absent_photo() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    photo(&a, "x.jpg");
    std::fs::create_dir_all(&b).unwrap();
    sidecar::update(&b, "x.jpg", |e| e.star = true).unwrap();
    use std::os::windows::fs::OpenOptionsExt;
    let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(a.join("x.jpg")).unwrap();
    assert!(files::transfer_photo(&a, "x.jpg", &b, false).is_err());
    drop(held);
    assert!(sidecar::read(&b)["x.jpg"].star);
    assert!(a.join("x.jpg").is_file());
}

fn with_original(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir.join(ORIGINALS)).unwrap();
    std::fs::write(dir.join(name), b"edited").unwrap();
    std::fs::write(backup_of(dir, name), b"original").unwrap();
    sidecar::update(&dir.join(ORIGINALS), name, |e| e.filters = "bw=1;".into()).unwrap();
    sidecar::update(dir, name, |e| e.star = true).unwrap();
}

#[test]
fn moving_a_photo_never_replaces_or_adopts_a_left_over_original() {
    for own_original in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir_all(b.join(ORIGINALS)).unwrap();
        std::fs::write(backup_of(&b, "x.jpg"), b"left over").unwrap();
        if own_original {
            with_original(&a, "x.jpg");
        } else {
            photo(&a, "x.jpg");
        }
        let n = files::transfer_photo(&a, "x.jpg", &b, false).unwrap();
        assert_eq!(n, "x-001.jpg");
        assert_eq!(std::fs::read(backup_of(&b, "x.jpg")).unwrap(), b"left over");
        assert_eq!(is_saved(&b, &n), own_original);
        // renaming onto it is refused, and nothing has moved
        assert!(files::rename_photo(&b, &n, "x.jpg").is_err());
        assert!(b.join(&n).is_file());
    }
}

#[test]
fn a_move_that_fails_half_way_changes_nothing() {
    for copy in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        with_original(&a, "x.jpg");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join(ORIGINALS), b"a file where the folder has to go").unwrap();
        assert!(files::transfer_photo(&a, "x.jpg", &b, copy).is_err());
        assert_eq!(std::fs::read(a.join("x.jpg")).unwrap(), b"edited");
        assert_eq!(std::fs::read(backup_of(&a, "x.jpg")).unwrap(), b"original");
        assert!(sidecar::read(&a)["x.jpg"].star);
        assert_eq!(sidecar::read(&a.join(ORIGINALS))["x.jpg"].filters, "bw=1;");
        assert!(!b.join("x.jpg").exists());
        assert!(!sidecar::path_for(&b).exists());
    }
    // the original is held by another program: the photo goes back to where it was
    use std::os::windows::fs::OpenOptionsExt;
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    with_original(&a, "x.jpg");
    std::fs::create_dir_all(&b).unwrap();
    let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(backup_of(&a, "x.jpg")).unwrap();
    assert!(files::transfer_photo(&a, "x.jpg", &b, false).is_err());
    drop(held);
    assert_eq!(std::fs::read(a.join("x.jpg")).unwrap(), b"edited");
    assert!(sidecar::read(&a)["x.jpg"].star);
    assert!(!b.join("x.jpg").exists() && !b.join(ORIGINALS).exists() && !sidecar::path_for(&b).exists());
}

/// Every edit, with numbers no slider gives, on ordinary and tiny pictures.
#[test]
fn no_recipe_stops_or_hangs_the_program() {
    let kinds = [
        ("rot", 1), ("flip", 1), ("crop", 4), ("tilt", 1), ("autolight", 2), ("autocolor", 3), ("enhance", 6), ("fill", 1), ("unsharp2", 1),
        ("PicnikGrain", 2), ("sat", 1), ("radblur", 4), ("glow2", 2), ("radsat", 4), ("cp_tune", 7), ("cp_details", 2), ("cp_vignette", 5), ("cp_hdr", 3),
    ];
    let values = ["0", "1", "-1", "0.5", "135", "10000000", "-10000000", "3e38", "-3e38"];
    let mut recipes: Vec<String> = kinds.iter().flat_map(|(k, n)| values.map(|v| format!("{k}=1,{};", vec![v; *n].join(",")))).collect();
    recipes.extend(["crop=1,1,0,1,1;", "crop=1,0,1,1,1;", "crop=1,0,0,0,0;crop=1,1,1,1,1;", "glow2=1,1,10000000;"].map(String::from));
    for v in values {
        recipes.push(format!("finetune2=1,{v},{v},{v},ff102030,{v};"));
        recipes.push(format!("PicnikTint=1,{v},ff102030;"));
        recipes.push(format!("dir_tint=1,{v},{v},{v},{v},ff102030,{v};"));
    }
    let mut bad = Vec::new();
    for (w, h) in [(24usize, 16usize), (16, 16), (1, 1)] {
        let img = Img { w, h, px: (0..w * h * 3).map(|i| (i % 7) as f32 / 7.0).collect() };
        for r in &recipes {
            let ops = recipe::parse(r);
            assert!(!ops.iter().any(|o| matches!(o, recipe::Op::Unknown(_))) || r.starts_with("flip"), "not an edit: {r}");
            let start = Instant::now();
            let done = std::panic::catch_unwind(|| {
                render::output_size(w as f32, h as f32, &ops);
                let out = render::apply_scaled(&img, &ops, 0.25);
                assert!(out.w >= 1 && out.h >= 1 && out.w.max(out.h) <= w.max(h), "{}x{}", out.w, out.h);
            });
            if done.is_err() || start.elapsed() > Duration::from_secs(2) {
                bad.push(format!("{w}x{h} {r} {:?}", start.elapsed()));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn a_damaged_photo_or_an_impossible_year_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    let broken = [0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xFF, 0, 0, 0, 0, 0];
    std::fs::write(d.path().join("a.jpg"), broken).unwrap();
    assert!(dates::adjust(d.path(), "a.jpg", dates::Change::Shift(60), 0).is_err());
    assert_eq!(std::fs::read(d.path().join("a.jpg")).unwrap(), broken);

    let before = photo(d.path(), "b.jpg");
    let year = 366 * 86400;
    assert!(dates::adjust(d.path(), "b.jpg", dates::Change::Shift(9000 * year), 0).is_err());
    assert_eq!(std::fs::read(d.path().join("b.jpg")).unwrap(), before);
    // with a date inside, the other way round
    assert!(dates::adjust(d.path(), "b.jpg", dates::Change::Set(0), 0).unwrap());
    let before = std::fs::read(d.path().join("b.jpg")).unwrap();
    for years in [9000, -3000] {
        assert!(dates::adjust(d.path(), "b.jpg", dates::Change::Shift(years * year), 0).is_err());
        assert_eq!(std::fs::read(d.path().join("b.jpg")).unwrap(), before);
    }
}

#[test]
fn exports_with_one_name_all_arrive() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out");
    let n = 12;
    for i in 0..n {
        photo(&d.path().join(i.to_string()), "x.jpg");
    }
    let opt = export::ExportOptions { max_edge: None, quality: 80 };
    let start = std::sync::Barrier::new(n);
    let mut written: Vec<_> = std::thread::scope(|s| {
        let all: Vec<_> = (0..n)
            .map(|i| {
                let (src, out, opt, start) = (d.path().join(i.to_string()).join("x.jpg"), &out, &opt, &start);
                s.spawn(move || {
                    start.wait();
                    export::export(&src, 1, &[], out, opt).unwrap()
                })
            })
            .collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    written.sort();
    written.dedup();
    assert_eq!(written.len(), n);
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), n);
}

#[test]
fn damaged_settings_are_kept_and_pictures_is_not_added() {
    let d = tempfile::tempdir().unwrap();
    // the only test here that uses the settings file
    unsafe { std::env::set_var("CASAPIC_DATA", d.path()) };
    let f = d.path().join("settings.json");
    let damaged = br#"{"folders":[{"path":"D:\\Pho"#;
    std::fs::write(&f, damaged).unwrap();
    let mut s = settings::Settings::load();
    assert!(s.folders.is_empty(), "{:?}", s.folders);
    s.folders_confirmed = true;
    s.save().unwrap();
    let kept = std::fs::read_dir(d.path()).unwrap().flatten().any(|e| std::fs::read(e.path()).unwrap() == damaged);
    assert!(kept, "the damaged file is still there under another name");
    assert!(settings::Settings::load().folders_confirmed);
}

#[test]
fn a_renamed_folder_is_followed_whatever_its_letters() {
    use std::path::PathBuf;
    for (from, below) in [("C:\\\u{130}zmir", "2019"), ("C:\\\u{130}\u{130}\u{130}", "a"), ("C:\\Trip", "Day 1")] {
        let mut s = settings::Settings::default();
        let (from, to) = (PathBuf::from(from), PathBuf::from("D:\\Old\\New"));
        s.set(&from, Some(settings::Scan::Always));
        s.set(&from.join(below), Some(settings::Scan::Remove));
        s.folder_moved(&from, &to);
        let paths: Vec<_> = s.folders.iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, [to.clone(), to.join(below)]);
    }
}
