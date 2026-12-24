//! `VolumeIndex`: the in-memory entry table for one volume.

use std::collections::HashMap;

use smallvec::SmallVec;

use crate::model::{Entry, NO_PARENT, RawEntry, UsnState, VolumeInfo, flags};

/// Maximum number of ancestors `full_path` will follow.
const MAX_DEPTH: usize = 4096;

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;

pub struct VolumeIndex {
    info: VolumeInfo,
    pub usn: Option<UsnState>,
    entries: Vec<Entry>,
    /// Original-case names, addressed by `Entry::name_off/len`.
    names: String,
    /// Lowercased names, addressed by `Entry::lower_off/len`.
    lowers: String,
    by_frn: HashMap<u64, SmallVec<[u32; 2]>>,
    /// Slot of the volume root entry, if the scan contained it.
    root: Option<u32>,
    live: usize,
}

impl VolumeIndex {
    /// Build an index from a raw scan. One entry is created per `RawEntry`
    /// (hard links are separate entries). Entries whose parent chain does not
    /// reach the root (missing parent, or a cycle) are flagged `ORPHAN`.
    pub fn build(info: VolumeInfo, raws: Vec<RawEntry>) -> VolumeIndex {
        let mut ix = VolumeIndex {
            info,
            usn: None,
            entries: Vec::with_capacity(raws.len()),
            names: String::new(),
            lowers: String::new(),
            by_frn: HashMap::with_capacity(raws.len()),
            root: None,
            live: 0,
        };
        let mut parent_frns: Vec<u64> = Vec::with_capacity(raws.len());
        for raw in raws {
            let idx = ix.entries.len() as u32;
            let is_root = raw.frn == ix.info.root_frn;
            let name: &str = if is_root { "" } else { &raw.name };
            let (name_off, name_len) = push_str(&mut ix.names, name);
            let (lower_off, lower_len) = push_str(&mut ix.lowers, &name.to_lowercase());
            let mut f = 0u16;
            if raw.is_dir {
                f |= flags::DIR;
            }
            if raw.attrs & ATTR_HIDDEN != 0 {
                f |= flags::HIDDEN;
            }
            if raw.attrs & ATTR_SYSTEM != 0 {
                f |= flags::SYSTEM;
            }
            ix.entries.push(Entry {
                frn: raw.frn,
                parent: NO_PARENT,
                name_off,
                name_len,
                lower_off,
                lower_len,
                size: raw.size,
                mtime: raw.mtime,
                ctime: raw.ctime,
                flags: f,
            });
            parent_frns.push(raw.parent_frn);
            ix.by_frn.entry(raw.frn).or_default().push(idx);
            if is_root && ix.root.is_none() {
                ix.root = Some(idx);
            }
        }
        ix.resolve_parents(&parent_frns);
        ix.live = ix
            .entries
            .iter()
            .filter(|e| e.flags & flags::DELETED == 0)
            .count();
        ix
    }

    /// Link every entry to its parent slot (`parent_frns[i]` is the parent
    /// FRN of slot `i`), then flag every entry that cannot reach the root as
    /// `ORPHAN`. Safe on broken chains: cycles and missing parents terminate.
    fn resolve_parents(&mut self, parent_frns: &[u64]) {
        debug_assert_eq!(parent_frns.len(), self.entries.len());
        for (i, &parent_frn) in parent_frns.iter().enumerate() {
            let parent = if Some(i as u32) == self.root {
                NO_PARENT
            } else {
                self.dir_slot(parent_frn).unwrap_or(NO_PARENT)
            };
            self.entries[i].parent = parent;
        }
        self.flag_unreachable();
    }

    /// The slot of the directory with this FRN, if any.
    fn dir_slot(&self, frn: u64) -> Option<u32> {
        self.by_frn
            .get(&frn)?
            .iter()
            .copied()
            .find(|&s| self.entries[s as usize].flags & flags::DIR != 0)
    }

    /// Walk each entry's parent chain once (memoised by a state vector) and
    /// set `ORPHAN` on every entry that does not end at the root.
    fn flag_unreachable(&mut self) {
        const UNVISITED: u8 = 0;
        const IN_PROGRESS: u8 = 1;
        const OK: u8 = 2;
        const BAD: u8 = 3;

        let n = self.entries.len();
        let mut state = vec![UNVISITED; n];
        let mut stack: Vec<usize> = Vec::new();
        for start in 0..n {
            if state[start] != UNVISITED {
                continue;
            }
            stack.clear();
            let mut cur = start;
            let verdict = loop {
                match state[cur] {
                    OK => break OK,
                    // IN_PROGRESS reached again means a parent cycle.
                    BAD | IN_PROGRESS => break BAD,
                    _ => {
                        state[cur] = IN_PROGRESS;
                        stack.push(cur);
                        if Some(cur as u32) == self.root {
                            break OK;
                        }
                        let p = self.entries[cur].parent;
                        if p == NO_PARENT {
                            break BAD;
                        }
                        cur = p as usize;
                    }
                }
            };
            for &i in &stack {
                state[i] = verdict;
            }
        }
        for (e, s) in self.entries.iter_mut().zip(&state) {
            if *s == BAD {
                e.flags |= flags::ORPHAN;
            } else {
                e.flags &= !flags::ORPHAN;
            }
        }
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    /// Entries that are not deleted.
    pub fn live_len(&self) -> usize {
        self.live
    }

    /// Total slots, including tombstones.
    pub fn slots(&self) -> u32 {
        self.entries.len() as u32
    }

    pub fn entry(&self, idx: u32) -> &Entry {
        &self.entries[idx as usize]
    }

    pub fn name(&self, idx: u32) -> &str {
        let e = self.entry(idx);
        &self.names[e.name_off as usize..(e.name_off + e.name_len) as usize]
    }

    pub fn lower_name(&self, idx: u32) -> &str {
        let e = self.entry(idx);
        &self.lowers[e.lower_off as usize..(e.lower_off + e.lower_len) as usize]
    }

    /// All slots for a FRN (more than one for hard links).
    pub fn find(&self, frn: u64) -> &[u32] {
        self.by_frn.get(&frn).map_or(&[], |v| v.as_slice())
    }

    /// Full Win32-style path, e.g. `C:\Users\Siti\x.docx`. Follows at most
    /// 4096 ancestors and stops on a cycle, so it always returns.
    pub fn full_path(&self, idx: u32) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = idx;
        for _ in 0..MAX_DEPTH {
            if Some(cur) != self.root {
                parts.push(self.name(cur));
            }
            let p = self.entry(cur).parent;
            if p == NO_PARENT || p == idx {
                break;
            }
            cur = p;
        }
        let mut out = String::with_capacity(
            self.info.root.len() + parts.iter().map(|p| p.len() + 1).sum::<usize>(),
        );
        out.push_str(&self.info.root);
        for (i, part) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push('\\');
            }
            out.push_str(part);
        }
        out
    }

    /// False for deleted entries, orphans, and the root itself.
    pub fn is_searchable(&self, idx: u32) -> bool {
        Some(idx) != self.root && self.entry(idx).flags & (flags::DELETED | flags::ORPHAN) == 0
    }
}

/// Append `s` to `arena`, returning `(offset, len)`.
fn push_str(arena: &mut String, s: &str) -> (u32, u32) {
    let off = arena.len() as u32;
    arena.push_str(s);
    (off, s.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FsKind, RawEntry, VolumeInfo};

    fn vol() -> VolumeInfo {
        VolumeInfo { serial: 0xABCD_0001, root: "C:\\".to_string(), fs: FsKind::Ntfs, root_frn: 5 }
    }

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool) -> RawEntry {
        RawEntry { frn, parent_frn: parent, name: name.to_string(), is_dir, size: 0, mtime: 0, ctime: 0, attrs: 0 }
    }

    #[test] fn builds_paths() {
        let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(30,5,"Users",true), raw(31,30,"Siti",true), raw(40,31,"Laporan LNPT.docx",false)]);
        let i = ix.find(40)[0];
        assert_eq!(ix.full_path(i), r"C:\Users\Siti\Laporan LNPT.docx");
        assert_eq!(ix.full_path(ix.find(5)[0]), r"C:\");
        assert_eq!(ix.live_len(), 4);
    }
    #[test] fn unicode_lowercase() {
        let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(9,5,"ÉCOLE 日本 😀.TXT",false)]);
        assert_eq!(ix.lower_name(ix.find(9)[0]), "école 日本 😀.txt");
        assert_eq!(ix.name(ix.find(9)[0]), "ÉCOLE 日本 😀.TXT");
    }
    #[test] fn orphan_not_searchable() {
        let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(50,999,"lost.txt",false)]);
        let i = ix.find(50)[0];
        assert!(!ix.is_searchable(i));
    }
    #[test] fn parent_cycle_terminates() {
        let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(60,61,"a",true), raw(61,60,"b",true)]);
        let p = ix.full_path(ix.find(60)[0]);   // must return, not hang
        assert!(p.ends_with("a"));
        assert!(!ix.is_searchable(ix.find(60)[0]));
    }
    #[test] fn hard_links_are_separate_entries() {
        let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(30,5,"A",true), raw(31,5,"B",true), raw(70,30,"x.txt",false), raw(70,31,"y.txt",false)]);
        assert_eq!(ix.find(70).len(), 2);
    }
    #[test] fn long_path_over_260() {
        let mut v = vec![raw(5,5,".",true)];
        for d in 0..40u64 { v.push(raw(100+d, if d==0 {5} else {99+d}, "folder_dua_puluh", true)); }
        let ix = VolumeIndex::build(vol(), v);
        assert!(ix.full_path(ix.find(139)[0]).len() > 260);
    }
}
