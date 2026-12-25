//! Slow-mode patching: one directory is listed again and its entries in the
//! index are brought in line with the listing.
//!
//! Names are matched ignoring case. A name only in the listing is inserted
//! (a new directory is walked through `walk_new_dir` and its whole subtree
//! inserted); a name only in the index is removed with
//! [`VolumeIndex::remove_link`], so its descendants become orphans as in
//! Plan 1; a name in both whose size, times or attributes differ gets
//! [`VolumeIndex::update_meta`]. A name whose case alone changed, or that
//! turned from a file into a directory (or back), is removed and inserted
//! again; a directory keeps its frn so its children are adopted again.
//!
//! Walked volumes have no real file references, so new entries get
//! synthetic frns counting up from the largest frn in the index.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cari_core::VolumeIndex;
use cari_core::model::{Meta, RawEntry, flags};

/// What [`refresh_dir`] changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshStats {
    /// Entries inserted, the subtrees of new directories included.
    pub added: usize,
    /// Names removed from the directory (their descendants are orphaned,
    /// not counted).
    pub removed: usize,
    /// Names whose metadata, case or kind changed.
    pub updated: usize,
}

impl RefreshStats {
    pub fn changed(&self) -> bool {
        self.added + self.removed + self.updated > 0
    }
}

/// Brings the children of directory `dir_slot` in line with `listing`, its
/// entries as [`cari_fallback::list_dir`] returns them (frns are ignored).
/// `walk_new_dir` is called with the full path of each new directory and
/// returns its walk ([`cari_fallback::walk`]: the directory itself as frn 1
/// named `"."`, then its descendants), or nothing to leave it empty.
pub fn refresh_dir(
    ix: &mut VolumeIndex,
    dir_slot: u32,
    listing: Vec<RawEntry>,
    walk_new_dir: &mut dyn FnMut(&Path) -> Vec<RawEntry>,
) -> RefreshStats {
    // One pass: the directory's children, and the largest frn in use
    // (deleted slots included, so a frn is never reused).
    let mut children: HashMap<String, u32> = HashMap::new();
    let mut max_frn = 0u64;
    for s in 0..ix.slots() {
        let e = ix.entry(s);
        max_frn = max_frn.max(e.frn);
        if e.parent == dir_slot && e.flags & flags::DELETED == 0 && s != dir_slot {
            children.insert(ix.lower_name(s).to_string(), s);
        }
    }
    let mut next_frn = max_frn + 1;
    refresh_dir_with(ix, dir_slot, children, &mut next_frn, listing, walk_new_dir)
}

/// [`refresh_dir`] without its passes over the whole index: `children`
/// are the directory's live children by lowercase name, and `next_frn` is
/// above every frn the index has held (it moves past the frns given out).
/// Costs time in the size of the directory and its new subtrees only.
pub fn refresh_dir_with(
    ix: &mut VolumeIndex,
    dir_slot: u32,
    mut children: HashMap<String, u32>,
    next_frn: &mut u64,
    listing: Vec<RawEntry>,
    walk_new_dir: &mut dyn FnMut(&Path) -> Vec<RawEntry>,
) -> RefreshStats {
    let mut stats = RefreshStats::default();
    let dir_frn = ix.entry(dir_slot).frn;
    let dir_path = PathBuf::from(ix.full_path(dir_slot));

    let mut seen = std::collections::HashSet::new();
    for raw in listing {
        let key = raw.name.to_lowercase();
        // Two names equal but for case (a case-sensitive folder): keep the
        // first, as the index cannot hold both under one key here.
        if !seen.insert(key.clone()) {
            continue;
        }
        match children.remove(&key) {
            None => {
                stats.added += insert(ix, raw, dir_frn, &dir_path, next_frn, walk_new_dir);
            }
            Some(slot) => {
                let e = *ix.entry(slot);
                let was_dir = e.flags & flags::DIR != 0;
                if was_dir != raw.is_dir || ix.name(slot) != raw.name {
                    // Renamed in case only, or changed kind: insert it again.
                    // A directory that stays one keeps its frn, so the
                    // children orphaned by the removal are adopted again.
                    let name = ix.name(slot).to_string();
                    ix.remove_link(e.frn, dir_frn, &name);
                    if was_dir && raw.is_dir {
                        ix.insert(RawEntry {
                            frn: e.frn,
                            parent_frn: dir_frn,
                            ..raw
                        });
                    } else {
                        stats.added +=
                            insert(ix, raw, dir_frn, &dir_path, next_frn, walk_new_dir) - 1;
                    }
                    stats.updated += 1;
                } else if e.size != raw.size
                    || e.mtime != raw.mtime
                    || e.ctime != raw.ctime
                    || e.flags & META_FLAGS != meta_flags(&raw)
                {
                    ix.update_meta(
                        e.frn,
                        &Meta {
                            size: raw.size,
                            mtime: raw.mtime,
                            ctime: raw.ctime,
                            attrs: raw.attrs,
                            is_dir: raw.is_dir,
                        },
                    );
                    stats.updated += 1;
                }
            }
        }
    }
    for (_, slot) in children {
        let frn = ix.entry(slot).frn;
        let name = ix.name(slot).to_string();
        if ix.remove_link(frn, dir_frn, &name) {
            stats.removed += 1;
        }
    }
    stats
}

/// Flags that come from a file's metadata.
const META_FLAGS: u16 = flags::DIR | flags::HIDDEN | flags::SYSTEM;
const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;

fn meta_flags(raw: &RawEntry) -> u16 {
    let mut f = 0;
    if raw.is_dir {
        f |= flags::DIR;
    }
    if raw.attrs & ATTR_HIDDEN != 0 {
        f |= flags::HIDDEN;
    }
    if raw.attrs & ATTR_SYSTEM != 0 {
        f |= flags::SYSTEM;
    }
    f
}

/// Inserts `raw` into directory `dir_frn` (at `dir_path`) with a new frn,
/// and a new directory's walk below it. Returns how many entries were
/// inserted.
fn insert(
    ix: &mut VolumeIndex,
    raw: RawEntry,
    dir_frn: u64,
    dir_path: &Path,
    next_frn: &mut u64,
    walk_new_dir: &mut dyn FnMut(&Path) -> Vec<RawEntry>,
) -> usize {
    let frn = take(next_frn);
    let path = dir_path.join(&raw.name);
    let is_dir = raw.is_dir;
    ix.insert(RawEntry {
        frn,
        parent_frn: dir_frn,
        ..raw
    });
    if !is_dir {
        return 1;
    }
    let walked = walk_new_dir(&path);
    // The walk's own frns, mapped to new ones; its root is the directory
    // just inserted.
    let mut map: HashMap<u64, u64> = HashMap::with_capacity(walked.len());
    let mut root = None;
    for w in &walked {
        if w.frn == w.parent_frn && root.is_none() {
            root = Some(w.frn);
            map.insert(w.frn, frn);
        } else {
            map.insert(w.frn, take(next_frn));
        }
    }
    let mut added = 1;
    for w in walked {
        if Some(w.frn) == root {
            continue;
        }
        let Some(&parent) = map.get(&w.parent_frn) else {
            continue;
        };
        ix.insert(RawEntry {
            frn: map[&w.frn],
            parent_frn: parent,
            ..w
        });
        added += 1;
    }
    added
}

fn take(next: &mut u64) -> u64 {
    let n = *next;
    *next += 1;
    n
}

#[cfg(test)]
mod tests {
    use cari_core::model::{FsKind, VolumeInfo};

    use super::*;

    const ROOT: &str = r"C:\akar\";

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool, size: u64) -> RawEntry {
        RawEntry {
            frn,
            parent_frn: parent,
            name: name.into(),
            is_dir,
            size,
            mtime: 100,
            ctime: 50,
            attrs: if is_dir { 0x10 } else { 0x20 },
        }
    }

    /// A listing entry: frns 0, as `list_dir` gives them.
    fn listed(name: &str, is_dir: bool, size: u64) -> RawEntry {
        raw(0, 0, name, is_dir, size)
    }

    fn index(raws: Vec<RawEntry>) -> VolumeIndex {
        let info = VolumeInfo {
            serial: 7,
            root: ROOT.into(),
            fs: FsKind::Other("folder".into()),
            root_frn: 1,
        };
        VolumeIndex::build(info, raws)
    }

    fn base() -> VolumeIndex {
        index(vec![
            raw(1, 1, ".", true, 0),
            raw(2, 1, "Dokumen", true, 0),
            raw(3, 2, "lama.txt", false, 10),
            raw(4, 2, "kekal.txt", false, 5),
            raw(5, 2, "ubah.txt", false, 1),
            raw(6, 2, "Folder", true, 0),
            raw(7, 6, "anak.txt", false, 1),
        ])
    }

    fn slot_of(ix: &VolumeIndex, path: &str) -> u32 {
        ix.iter_live()
            .find(|&s| ix.full_path(s) == path)
            .unwrap_or_else(|| panic!("{path} not in the index"))
    }

    /// Full paths of every searchable entry, sorted.
    fn paths(ix: &VolumeIndex) -> Vec<String> {
        let mut out: Vec<String> = ix
            .iter_live()
            .filter(|&s| ix.is_searchable(s))
            .map(|s| ix.full_path(s))
            .collect();
        out.sort();
        out
    }

    fn no_walk(p: &Path) -> Vec<RawEntry> {
        panic!("unexpected walk of {}", p.display())
    }

    #[test]
    fn refresh_dir_adds_removes_updates() {
        let mut ix = base();
        let dir = slot_of(&ix, r"C:\akar\Dokumen");
        let listing = vec![
            listed("kekal.txt", false, 5),
            listed("ubah.txt", false, 2),
            listed("baru.txt", false, 3),
            listed("Folder", true, 0),
        ];
        let stats = refresh_dir(&mut ix, dir, listing, &mut no_walk);
        assert_eq!(
            stats,
            RefreshStats {
                added: 1,
                removed: 1,
                updated: 1
            }
        );
        assert_eq!(
            paths(&ix),
            [
                r"C:\akar\Dokumen",
                r"C:\akar\Dokumen\Folder",
                r"C:\akar\Dokumen\Folder\anak.txt",
                r"C:\akar\Dokumen\baru.txt",
                r"C:\akar\Dokumen\kekal.txt",
                r"C:\akar\Dokumen\ubah.txt",
            ]
        );
        let ubah = slot_of(&ix, r"C:\akar\Dokumen\ubah.txt");
        assert_eq!(ix.entry(ubah).size, 2);
        let baru = slot_of(&ix, r"C:\akar\Dokumen\baru.txt");
        assert_eq!(ix.entry(baru).size, 3);
        assert!(ix.entry(baru).frn > 7, "synthetic frn after the largest");

        // The same listing again changes nothing.
        let again = vec![
            listed("kekal.txt", false, 5),
            listed("ubah.txt", false, 2),
            listed("baru.txt", false, 3),
            listed("Folder", true, 0),
        ];
        let stats = refresh_dir(&mut ix, dir, again, &mut no_walk);
        assert!(!stats.changed(), "{stats:?}");
    }

    #[test]
    fn names_match_ignoring_case_and_a_case_change_is_renamed() {
        let mut ix = base();
        let dir = slot_of(&ix, r"C:\akar\Dokumen");
        let listing = vec![
            listed("lama.txt", false, 10),
            listed("kekal.txt", false, 5),
            listed("ubah.txt", false, 1),
            listed("FOLDER", true, 0),
        ];
        let stats = refresh_dir(&mut ix, dir, listing, &mut no_walk);
        assert_eq!((stats.added, stats.removed, stats.updated), (0, 0, 1));
        // Renamed, and its child adopted again without a walk.
        assert!(paths(&ix).contains(&r"C:\akar\Dokumen\FOLDER\anak.txt".to_string()));
        assert!(!paths(&ix).contains(&r"C:\akar\Dokumen\Folder".to_string()));
    }

    #[test]
    fn refresh_dir_new_directory_is_walked() {
        let mut ix = base();
        let root = slot_of(&ix, r"C:\akar\");
        let mut walked = Vec::new();
        let mut walk = |p: &Path| {
            walked.push(p.to_path_buf());
            vec![
                raw(1, 1, ".", true, 0),
                raw(2, 1, "a.txt", false, 1),
                raw(3, 1, "sub", true, 0),
                raw(4, 3, "b.txt", false, 1),
            ]
        };
        let listing = vec![listed("Dokumen", true, 0), listed("Projek", true, 0)];
        let stats = refresh_dir(&mut ix, root, listing, &mut walk);
        assert_eq!(walked, [PathBuf::from(r"C:\akar\Projek")]);
        assert_eq!((stats.added, stats.removed, stats.updated), (4, 0, 0));
        let all = paths(&ix);
        for p in [
            r"C:\akar\Projek",
            r"C:\akar\Projek\a.txt",
            r"C:\akar\Projek\sub",
            r"C:\akar\Projek\sub\b.txt",
            r"C:\akar\Dokumen\lama.txt",
        ] {
            assert!(all.contains(&p.to_string()), "{p} missing from {all:?}");
        }
        // Every frn is distinct.
        let mut frns: Vec<u64> = ix.iter_live().map(|s| ix.entry(s).frn).collect();
        let n = frns.len();
        frns.sort_unstable();
        frns.dedup();
        assert_eq!(frns.len(), n);
    }

    #[test]
    fn file_turned_directory_is_replaced_and_walked() {
        let mut ix = base();
        let dir = slot_of(&ix, r"C:\akar\Dokumen");
        let listing = vec![
            listed("lama.txt", true, 0),
            listed("kekal.txt", false, 5),
            listed("ubah.txt", false, 1),
            listed("Folder", true, 0),
        ];
        let mut walk = |_: &Path| vec![raw(1, 1, ".", true, 0), raw(2, 1, "isi.txt", false, 1)];
        let stats = refresh_dir(&mut ix, dir, listing, &mut walk);
        assert_eq!(stats.updated, 1);
        let lama = slot_of(&ix, r"C:\akar\Dokumen\lama.txt");
        assert!(ix.entry(lama).flags & flags::DIR != 0);
        assert!(paths(&ix).contains(&r"C:\akar\Dokumen\lama.txt\isi.txt".to_string()));
    }
}
