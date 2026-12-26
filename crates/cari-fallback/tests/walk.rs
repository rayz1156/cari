#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use cari_core::VolumeIndex;
use cari_core::model::{FsKind, RawEntry, VolumeInfo};
use cari_fallback::{WALK_CANCEL_EVERY, walk, walk_with_progress};

/// A unique directory under the temp folder, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cari-walk-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(verbatim(&dir));
        fs::create_dir_all(&dir).expect("create temp dir");
        Temp(dir)
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.0.join(rel);
        fs::create_dir_all(&p).expect("create dir");
        p
    }

    fn file(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.0.join(rel);
        fs::write(&p, content).expect("write file");
        p
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        // Verbatim, so long paths go too. Junctions are removed, not followed.
        let _ = fs::remove_dir_all(verbatim(&self.0));
    }
}

fn verbatim(p: &Path) -> PathBuf {
    PathBuf::from(format!(r"\\?\{}", p.display()))
}

fn index(root: &Path, raws: Vec<RawEntry>) -> VolumeIndex {
    let info = VolumeInfo {
        serial: 0,
        root: format!(r"{}\", root.display()),
        fs: FsKind::Other("walk".into()),
        root_frn: 1,
    };
    VolumeIndex::build(info, raws)
}

/// Sorted paths relative to `root` of every entry but the root, after
/// checking that all of them hang off the root.
fn paths(root: &Path, raws: Vec<RawEntry>) -> Vec<String> {
    let n = raws.len();
    let ix = index(root, raws);
    let prefix = format!(r"{}\", root.display());
    let mut out: Vec<String> = ix
        .iter_live()
        .filter(|&i| ix.entry(i).frn != 1)
        .map(|i| {
            assert!(ix.is_searchable(i), "orphan: {}", ix.full_path(i));
            let full = ix.full_path(i);
            full.strip_prefix(&prefix).expect("under root").to_owned()
        })
        .collect();
    assert_eq!(out.len() + 1, n);
    out.sort();
    out
}

/// Create a junction; false (with a note) if this machine refuses.
fn junction(link: &Path, target: &Path) -> bool {
    let ok = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        println!("skipped: mklink /J failed");
    }
    ok
}

#[test]
fn nested_tree_has_correct_parent_links() {
    let t = Temp::new();
    t.dir(r"a\b\c");
    t.file("one.txt", "1");
    t.file(r"a\two.txt", "22");
    t.file(r"a\b\three.txt", "333");
    t.file(r"a\b\c\four.txt", "4444");
    t.file(r"a\b\c\Lima É 五.txt", "55555");

    let raws = walk(&t.0, &[]);
    assert_eq!(raws.len(), 9);

    let root = raws.iter().find(|r| r.frn == 1).expect("root");
    assert_eq!(
        (root.parent_frn, root.name.as_str(), root.is_dir),
        (1, ".", true)
    );
    let mut frns: Vec<u64> = raws.iter().map(|r| r.frn).collect();
    frns.sort();
    assert_eq!(frns, (1..=9).collect::<Vec<u64>>());

    assert_eq!(
        paths(&t.0, raws),
        [
            "a",
            r"a\b",
            r"a\b\c",
            r"a\b\c\Lima É 五.txt",
            r"a\b\c\four.txt",
            r"a\b\three.txt",
            r"a\two.txt",
            "one.txt",
        ]
    );
}

#[test]
fn metadata_comes_from_the_file_system() {
    use std::os::windows::fs::MetadataExt;
    let t = Temp::new();
    let d = t.dir("d");
    let f = t.file("f.bin", "12345");
    let raws = walk(&t.0, &[]);
    for (name, path, is_dir, size) in [("d", d, true, 0), ("f.bin", f, false, 5)] {
        let r = raws.iter().find(|r| r.name == name).expect(name);
        let m = fs::metadata(path).expect("metadata");
        assert_eq!((r.is_dir, r.size), (is_dir, size));
        assert_eq!(r.ctime, m.creation_time() as i64);
        assert_eq!(r.mtime, m.last_write_time() as i64);
        assert_eq!(r.attrs, m.file_attributes());
    }
}

#[test]
fn path_over_300_chars_is_present() {
    let t = Temp::new();
    let (a, b) = ("a".repeat(100), "b".repeat(100));
    let name = format!("{}.txt", "c".repeat(100));
    let rel = format!(r"{a}\{b}\{name}");
    fs::create_dir_all(verbatim(&t.0.join(&a).join(&b))).expect("long dirs");
    fs::write(verbatim(&t.0.join(&rel)), "x").expect("long file");
    assert!(t.0.join(&rel).as_os_str().len() > 300);

    assert!(paths(&t.0, walk(&t.0, &[])).contains(&rel));
}

#[test]
fn junction_to_own_parent_is_listed_and_not_followed() {
    let t = Temp::new();
    let a = t.dir("a");
    t.file(r"a\f.txt", "f");
    if !junction(&a.join("loop"), &a) {
        return;
    }
    let raws = walk(&t.0, &[]);
    let link = raws
        .iter()
        .find(|r| r.name == "loop")
        .expect("junction entry");
    assert!(link.is_dir);
    assert_ne!(link.attrs & 0x400, 0);
    assert_eq!(paths(&t.0, raws), ["a", r"a\f.txt", r"a\loop"]);
}

#[test]
fn junction_to_directory_with_content_is_not_traversed() {
    let t = Temp::new();
    let outside = Temp::new();
    outside.file("secret.txt", "s");
    if !junction(&t.0.join("link"), &outside.0) {
        return;
    }
    assert_eq!(paths(&t.0, walk(&t.0, &[])), ["link"]);
}

#[test]
fn excluded_paths_match_whole_components_ignoring_case() {
    let t = Temp::new();
    t.dir(r"Foo\inner");
    t.file(r"Foo\inner\x.txt", "x");
    t.dir("Foobar");
    t.file(r"Foobar\y.txt", "y");
    t.file("skip.txt", "s");
    let excluded = [
        PathBuf::from(format!(r"{}\fOO\", t.0.display()).to_uppercase()),
        t.0.join("SKIP.TXT"),
    ];
    assert_eq!(
        paths(&t.0, walk(&t.0, &excluded)),
        ["Foobar", r"Foobar\y.txt"]
    );
}

#[test]
fn excluded_ancestor_of_the_root_leaves_only_the_root() {
    let t = Temp::new();
    let sub = t.dir(r"a\sub");
    t.file(r"a\sub\x.txt", "x");
    let raws = walk(&sub, &[t.0.join("a")]);
    assert_eq!(raws.len(), 1);
    assert_eq!(raws[0].frn, 1);
}

#[test]
fn unreadable_directory_is_listed_without_children() {
    let t = Temp::new();
    let locked = t.dir("locked");
    t.file(r"locked\x.txt", "x");
    t.file("ok.txt", "o");
    // Deny "list folder" to Everyone (S-1-1-0); undone before cleanup.
    let icacls = |args: &[&str]| {
        Command::new("icacls")
            .arg(&locked)
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !icacls(&["/deny", "*S-1-1-0:(RD)"]) || fs::read_dir(&locked).is_ok() {
        println!("skipped: could not make a directory unreadable");
        icacls(&["/remove:d", "*S-1-1-0"]);
        return;
    }
    let raws = walk(&t.0, &[]);
    icacls(&["/remove:d", "*S-1-1-0"]);
    assert_eq!(paths(&t.0, raws), ["locked", "ok.txt"]);
}

#[test]
fn missing_root_yields_only_the_root() {
    let t = Temp::new();
    let raws = walk(&t.0.join("nope"), &[]);
    assert_eq!(raws.len(), 1);
    assert!(raws[0].is_dir);
}

#[test]
fn list_dir_lists_one_level_with_metadata() {
    let t = Temp::new();
    t.dir(r"sub\dalam");
    t.file(r"sub\dalam\jauh.txt", "x");
    let f = t.file("atas.txt", "12345");
    let listing = cari_fallback::list_dir(&t.0).expect("list");
    let mut names: Vec<&str> = listing.iter().map(|r| r.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["atas.txt", "sub"]);
    let file = listing.iter().find(|r| r.name == "atas.txt").unwrap();
    let meta = fs::metadata(&f).unwrap();
    use std::os::windows::fs::MetadataExt;
    assert_eq!(file.size, 5);
    assert!(!file.is_dir);
    assert_eq!(file.mtime, meta.last_write_time() as i64);
    assert_eq!(file.attrs, meta.file_attributes());
    let sub = listing.iter().find(|r| r.name == "sub").unwrap();
    assert!(sub.is_dir);
    assert_eq!(sub.size, 0);
    assert!(listing.iter().all(|r| r.frn == 0 && r.parent_frn == 0));
}

#[test]
fn list_dir_of_empty_and_missing_dirs() {
    let t = Temp::new();
    let empty = t.dir("kosong");
    assert!(cari_fallback::list_dir(&empty).expect("list").is_empty());
    assert!(cari_fallback::list_dir(&t.0.join("tiada")).is_err());
}

#[test]
fn cancelled_walk_lists_nothing_below_the_root() {
    let t = Temp::new();
    t.dir(r"a\b");
    t.file(r"a\b\c.txt", "x");
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let entries = cari_fallback::walk_cancellable(&t.0, &[], &cancel);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(walk(&t.0, &[]).len(), 4);
}

/// The 8.3 name of `p`, if the volume makes them.
fn short_path(p: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buf` writable for its length.
    let n = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
}

/// `p` with every component in its long form, as the file system names it.
fn long_form(p: &Path) -> PathBuf {
    let full = std::fs::canonicalize(p).unwrap();
    let text = full.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_string())
}

#[test]
fn long_path_expands_short_names_and_misses_are_none() {
    let t = Temp::new();
    let made = t.dir("Folder Dengan Nama Panjang");
    // The temp folder itself may be named by an 8.3 form (on GitHub's runner
    // TEMP is C:\Users\RUNNER~1\...), so the expected long form comes from
    // the file system, not from the path the folder was made under.
    let long = long_form(&made);
    assert_eq!(
        cari_fallback::long_path(&made).as_deref(),
        Some(long.as_path())
    );
    assert_eq!(cari_fallback::long_path(&t.0.join("tiada")), None);
    match short_path(&long) {
        Some(short) if short != long => {
            assert_eq!(
                cari_fallback::long_path(&short).as_deref(),
                Some(long.as_path())
            );
        }
        // 8.3 names are off on this volume.
        _ => {}
    }
}

#[test]
fn a_listing_stops_soon_after_cancel() {
    use std::sync::atomic::AtomicBool;
    let t = Temp::new();
    for i in 0..10_000 {
        t.file(&format!("f{i}"), "");
    }
    let cancel = AtomicBool::new(false);
    let entries = walk_with_progress(&t.0, &[], &cancel, &|_| {
        cancel.store(true, Ordering::Relaxed);
    });
    assert!(cancel.load(Ordering::Relaxed), "progress was never called");
    assert!(entries.len() > 1, "{}", entries.len());
    assert!(
        entries.len() < 2 * WALK_CANCEL_EVERY + 1,
        "{}",
        entries.len()
    );
}
