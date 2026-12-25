//! `VolumeIndex`: the in-memory entry table for one volume.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use smallvec::SmallVec;

use crate::frn_table::FrnTable;
use crate::model::{Entry, Meta, NO_PARENT, RawEntry, UsnState, VolumeInfo, flags};

/// Maximum number of ancestors `full_path` will follow.
const MAX_DEPTH: usize = 4096;

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;

/// Hands out the starting value of [`VolumeIndex::relinks`]: each index
/// object (built, reassembled or cloned) starts in its own range of 2^32
/// values, so two different objects never report the same count.
static RELINK_EPOCH: AtomicU64 = AtomicU64::new(1);

fn fresh_relinks() -> u64 {
    RELINK_EPOCH.fetch_add(1, Ordering::Relaxed) << 32
}

pub struct VolumeIndex {
    info: VolumeInfo,
    pub usn: Option<UsnState>,
    entries: Vec<Entry>,
    /// Original-case names, addressed by `Entry::name_off/len`.
    names: String,
    /// Lowercased names, addressed by `Entry::lower_off/len`.
    lowers: String,
    by_frn: FrnTable,
    /// Slot of the volume root entry, if the scan contained it.
    root: Option<u32>,
    live: usize,
    /// Every `ORPHAN` slot, keyed by the FRN of its recorded (missing,
    /// non-directory or cyclic) parent. Only orphans are stored, so the cost
    /// is proportional to the number of broken entries. Entries leave this
    /// map when they become reachable; slots removed while orphaned are
    /// dropped lazily (readers skip `DELETED`, `compact` rebuilds).
    pending_children: HashMap<u64, Vec<u32>>,
    /// Number of entries whose `parent` is this slot. Lets a directory
    /// removal skip the O(n) search for orphaned children when it has none.
    /// Not persisted; derived from `parent`.
    child_count: Vec<u32>,
    /// See [`VolumeIndex::relinks`]. Not persisted.
    relinks: u64,
}

impl Clone for VolumeIndex {
    /// A copy is a different object: it gets its own [`VolumeIndex::relinks`]
    /// range, so a table derived from the original is never taken as
    /// current for the copy.
    fn clone(&self) -> Self {
        VolumeIndex {
            info: self.info.clone(),
            usn: self.usn.clone(),
            entries: self.entries.clone(),
            names: self.names.clone(),
            lowers: self.lowers.clone(),
            by_frn: self.by_frn.clone(),
            root: self.root,
            live: self.live,
            pending_children: self.pending_children.clone(),
            child_count: self.child_count.clone(),
            relinks: fresh_relinks(),
        }
    }
}

impl VolumeIndex {
    /// Build an index from a raw scan. One entry is created per `RawEntry`
    /// (hard links are separate entries). Entries whose parent chain does not
    /// reach the root (missing parent, or a cycle) are flagged `ORPHAN`.
    pub fn build(info: VolumeInfo, raws: Vec<RawEntry>) -> VolumeIndex {
        let name_bytes: usize = raws.iter().map(|r| r.name.len()).sum();
        let mut ix = VolumeIndex {
            info,
            usn: None,
            entries: Vec::with_capacity(raws.len()),
            // Reserved up front so the arenas never over-allocate by doubling.
            names: String::with_capacity(name_bytes),
            lowers: String::with_capacity(name_bytes),
            by_frn: FrnTable::with_capacity(0),
            root: None,
            live: 0,
            pending_children: HashMap::new(),
            child_count: Vec::with_capacity(raws.len()),
            relinks: fresh_relinks(),
        };
        let mut parent_frns: Vec<u64> = Vec::with_capacity(raws.len());
        for raw in raws {
            let idx = ix.push_entry(&raw);
            parent_frns.push(raw.parent_frn);
            if raw.frn == ix.info.root_frn && ix.root.is_none() {
                ix.root = Some(idx);
            }
        }
        ix.by_frn = FrnTable::from_entries(&ix.entries, |_| true);
        ix.resolve_parents(&parent_frns);
        ix.recount_children();
        ix.rebuild_pending(&parent_frns);
        ix.live = ix.entries.len();
        ix
    }

    /// Reassemble a persisted index, deriving `by_frn`, `pending_children`,
    /// `child_count` and the live count. The caller must have checked that
    /// every name range, slot and parent reference is valid.
    pub(crate) fn from_parts(
        info: VolumeInfo,
        usn: Option<UsnState>,
        entries: Vec<Entry>,
        names: String,
        lowers: String,
        root: Option<u32>,
        orphans: &[(u32, u64)],
    ) -> VolumeIndex {
        let is_live = |e: &Entry| e.flags & flags::DELETED == 0;
        let mut pending_children: HashMap<u64, Vec<u32>> = HashMap::new();
        for &(slot, parent_frn) in orphans {
            pending_children.entry(parent_frn).or_default().push(slot);
        }
        let mut ix = VolumeIndex {
            info,
            usn,
            by_frn: FrnTable::from_entries(&entries, is_live),
            live: entries.iter().filter(|e| is_live(e)).count(),
            entries,
            names,
            lowers,
            root,
            pending_children,
            child_count: Vec::new(),
            relinks: fresh_relinks(),
        };
        ix.recount_children();
        ix
    }

    /// Append `raw` to the arenas and entry table (unlinked, `parent` unset)
    /// and return its slot.
    fn push_entry(&mut self, raw: &RawEntry) -> u32 {
        let idx = self.entries.len() as u32;
        let name: &str = if raw.frn == self.info.root_frn {
            ""
        } else {
            &raw.name
        };
        let (name_off, name_len) = push_str(&mut self.names, name);
        let (lower_off, lower_len) = push_str(&mut self.lowers, &name.to_lowercase());
        self.entries.push(Entry {
            frn: raw.frn,
            parent: NO_PARENT,
            name_off,
            name_len,
            lower_off,
            lower_len,
            size: raw.size,
            mtime: raw.mtime,
            ctime: raw.ctime,
            flags: meta_flags(raw.is_dir, raw.attrs),
        });
        self.child_count.push(0);
        idx
    }

    /// Recompute `child_count` from the `parent` links.
    fn recount_children(&mut self) {
        self.child_count.clear();
        self.child_count.resize(self.entries.len(), 0);
        for e in &self.entries {
            if e.parent != NO_PARENT {
                self.child_count[e.parent as usize] += 1;
            }
        }
    }

    /// Re-link `slot` under `new` (or `NO_PARENT`), keeping `child_count` right.
    fn set_parent(&mut self, slot: u32, new: u32) {
        let old = self.entries[slot as usize].parent;
        if old != NO_PARENT {
            let c = &mut self.child_count[old as usize];
            *c = c.saturating_sub(1);
        }
        if new != NO_PARENT {
            self.child_count[new as usize] += 1;
        }
        self.entries[slot as usize].parent = new;
    }

    /// Recreate `pending_children` from the `ORPHAN` flags;
    /// `parent_frns[i]` is the recorded parent FRN of slot `i`.
    fn rebuild_pending(&mut self, parent_frns: &[u64]) {
        self.pending_children.clear();
        for (i, e) in self.entries.iter().enumerate() {
            if e.flags & flags::ORPHAN != 0 && Some(i as u32) != self.root {
                self.pending_children
                    .entry(parent_frns[i])
                    .or_default()
                    .push(i as u32);
            }
        }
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
        self.find(frn)
            .into_iter()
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

    /// All entry slots, deleted ones included.
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The lowercased-name arena. Names are appended in slot order and never
    /// moved (only `compact` rebuilds it, still in slot order), so
    /// `lower_off` is non-decreasing across slots.
    pub(crate) fn lower_arena(&self) -> &str {
        &self.lowers
    }

    /// The original-case name arena.
    pub(crate) fn name_arena(&self) -> &str {
        &self.names
    }

    /// All slots for a FRN (more than one for hard links), in unspecified
    /// order.
    pub fn find(&self, frn: u64) -> SmallVec<[u32; 2]> {
        self.by_frn.find(frn, &self.entries)
    }

    /// Full Win32-style path, e.g. `C:\Users\Siti\x.docx`. Follows at most
    /// 4096 ancestors and stops as soon as a slot repeats (a parent cycle),
    /// so it always returns promptly.
    pub fn full_path(&self, idx: u32) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let mut seen: SmallVec<[u32; 32]> = SmallVec::new();
        let mut cur = idx;
        for _ in 0..MAX_DEPTH {
            if seen.contains(&cur) {
                break;
            }
            seen.push(cur);
            if Some(cur) != self.root {
                parts.push(self.name(cur));
            }
            let p = self.entry(cur).parent;
            if p == NO_PARENT {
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

    /// How many times entries already in the index changed parent or
    /// reachability (a folder removed with entries below it, orphans
    /// adopted), or every slot was renumbered (`compact`). Inserting
    /// entries (always in new slots) and removing files or empty folders
    /// leave it alone: then every old slot keeps its path, so a table
    /// derived per slot (a privacy mask) stays right for the old slots and
    /// needs computing only for the new ones. Not persisted. Each index
    /// object starts at a value no other object in the process has had
    /// (clones included), so equal values mean the same object, unchanged
    /// in that way.
    pub fn relinks(&self) -> u64 {
        self.relinks
    }

    /// False for deleted entries, orphans, and the root itself.
    pub fn is_searchable(&self, idx: u32) -> bool {
        Some(idx) != self.root && self.entry(idx).flags & (flags::DELETED | flags::ORPHAN) == 0
    }

    /// Slots that are not deleted, in slot order.
    pub fn iter_live(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.slots()).filter(|&i| self.entries[i as usize].flags & flags::DELETED == 0)
    }

    /// Add an entry and return its slot. The parent is resolved against the
    /// directories already present; if it is missing (or itself orphaned) the
    /// entry is flagged `ORPHAN` and remembered in `pending_children`. A
    /// directory adopts any orphans waiting for its FRN.
    pub fn insert(&mut self, raw: RawEntry) -> u32 {
        let is_root = raw.frn == self.info.root_frn;
        // The same link (frn, parent, name) is never stored twice.
        if is_root {
            // A removed root is not returned: a fresh slot replaces it.
            if let Some(r) = self.root
                && self.entries[r as usize].flags & flags::DELETED == 0
            {
                return r;
            }
        } else if let Some(s) = self.find_link(raw.frn, raw.parent_frn, &raw.name) {
            return s;
        }
        // Resolve before registering the FRN so a directory cannot be its
        // own parent.
        let parent = if is_root {
            None
        } else {
            self.dir_slot(raw.parent_frn)
        };
        let idx = self.push_entry(&raw);
        self.by_frn.insert(raw.frn, idx, &self.entries);
        self.live += 1;
        if is_root {
            self.root = Some(idx);
        }
        let reachable = match parent {
            _ if Some(idx) == self.root => true,
            Some(p) => self.is_reachable(p),
            None => false,
        };
        self.set_parent(idx, parent.unwrap_or(NO_PARENT));
        if !reachable {
            self.entries[idx as usize].flags |= flags::ORPHAN;
            self.pending_children
                .entry(raw.parent_frn)
                .or_default()
                .push(idx);
        }
        if raw.is_dir {
            self.adopt_pending(idx);
        }
        idx
    }

    /// The slot of the hard link `frn` that lives in directory `parent_frn`
    /// under `name` (compared case-insensitively).
    pub fn find_link(&self, frn: u64, parent_frn: u64, name: &str) -> Option<u32> {
        let lower = name.to_lowercase();
        self.find(frn)
            .into_iter()
            .find(|&s| self.lower_name(s) == lower && self.link_in(s, parent_frn))
    }

    /// Remove the hard link `frn` that lives in directory `parent_frn` under
    /// `name` (compared case-insensitively). Returns whether one was removed.
    pub fn remove_link(&mut self, frn: u64, parent_frn: u64, name: &str) -> bool {
        let Some(slot) = self.find_link(frn, parent_frn, name) else {
            return false;
        };
        self.tombstone(slot);
        true
    }

    /// Remove every link of `frn`. Returns how many entries were removed.
    pub fn remove_frn(&mut self, frn: u64) -> usize {
        let slots = self.find(frn);
        for &s in &slots {
            self.tombstone(s);
        }
        slots.len()
    }

    /// Makes room for `additional` more entries, so that many inserts do
    /// not reallocate (which copies every entry). Live writers call it
    /// before the index is shared, where the copy costs no lock time.
    pub fn reserve(&mut self, additional: usize) {
        let mean_name = self.names.len() / self.entries.len().max(1) + 1;
        self.entries.reserve(additional);
        self.child_count.reserve(additional);
        self.names.reserve(additional * mean_name);
        self.lowers.reserve(additional * mean_name);
        self.by_frn.reserve(additional, &self.entries);
    }

    /// Room for further entries before a reallocation.
    pub fn spare_capacity(&self) -> usize {
        self.entries.capacity() - self.entries.len()
    }

    /// Apply new metadata to every link of `frn`.
    pub fn update_meta(&mut self, frn: u64, meta: &Meta) {
        let slots = self.find(frn);
        let fresh = meta_flags(meta.is_dir, meta.attrs);
        for &s in &slots {
            let e = &mut self.entries[s as usize];
            e.size = meta.size;
            e.mtime = meta.mtime;
            e.ctime = meta.ctime;
            e.flags = (e.flags & !META_FLAGS) | fresh;
        }
    }

    /// Drop `DELETED` slots and rebuild the arenas and maps. Slot numbers
    /// change; entries whose parent was removed become orphans (and are
    /// adopted again if a directory with that FRN is inserted later).
    pub fn compact(&mut self) {
        // Recorded parent FRN of every slot, so orphans keep their key.
        let mut orphan_key: HashMap<u32, u64> = HashMap::new();
        for (&frn, slots) in &self.pending_children {
            for &s in slots {
                orphan_key.insert(s, frn);
            }
        }
        let live = self.live;
        let mut remap = vec![NO_PARENT; self.entries.len()];
        let mut entries: Vec<Entry> = Vec::with_capacity(live);
        let mut parent_frns: Vec<u64> = Vec::with_capacity(live);
        let mut names = String::with_capacity(self.names.len());
        let mut lowers = String::with_capacity(self.lowers.len());
        for (old, e) in self.entries.iter().enumerate() {
            if e.flags & flags::DELETED != 0 {
                continue;
            }
            remap[old] = entries.len() as u32;
            let (name_off, name_len) = push_str(&mut names, self.name(old as u32));
            let (lower_off, lower_len) = push_str(&mut lowers, self.lower_name(old as u32));
            parent_frns.push(if e.parent != NO_PARENT {
                self.entries[e.parent as usize].frn
            } else {
                orphan_key.get(&(old as u32)).copied().unwrap_or(e.frn)
            });
            entries.push(Entry {
                name_off,
                name_len,
                lower_off,
                lower_len,
                ..*e
            });
        }
        for e in &mut entries {
            if e.parent != NO_PARENT {
                e.parent = remap[e.parent as usize];
            }
        }
        self.root = self
            .root
            .map(|r| remap[r as usize])
            .filter(|&r| r != NO_PARENT);
        self.entries = entries;
        self.names = names;
        self.lowers = lowers;
        self.by_frn = FrnTable::from_entries(&self.entries, |_| true);
        self.live = self.entries.len();
        self.recount_children();
        // A removed parent leaves `parent == NO_PARENT`; re-derive which
        // entries (and descendants) can no longer reach the root.
        self.flag_unreachable();
        self.rebuild_pending(&parent_frns);
        self.relinks += 1;
    }

    /// Slot of the volume root entry (possibly a tombstone).
    pub(crate) fn root_slot(&self) -> Option<u32> {
        self.root
    }

    /// `(slot, recorded parent FRN)` of every live orphan, sorted by slot.
    pub(crate) fn orphan_links(&self) -> Vec<(u32, u64)> {
        let is_live_orphan = |s: u32| {
            self.entries[s as usize].flags & (flags::DELETED | flags::ORPHAN) == flags::ORPHAN
        };
        let mut links: Vec<(u32, u64)> = self
            .pending_children
            .iter()
            .flat_map(|(&frn, slots)| slots.iter().map(move |&s| (s, frn)))
            .filter(|&(s, _)| is_live_orphan(s))
            .collect();
        // A slot can be listed twice, always under the same FRN.
        links.sort_unstable();
        links.dedup();
        links
    }

    /// True if `slot` is the root or reaches it (not `ORPHAN`).
    fn is_reachable(&self, slot: u32) -> bool {
        Some(slot) == self.root || self.entries[slot as usize].flags & flags::ORPHAN == 0
    }

    /// Whether `slot` is recorded as a child of the directory `parent_frn`.
    /// Unlinked orphans are looked up in `pending_children[parent_frn]`.
    fn link_in(&self, slot: u32, parent_frn: u64) -> bool {
        let p = self.entries[slot as usize].parent;
        if p != NO_PARENT {
            return self.entries[p as usize].frn == parent_frn;
        }
        self.pending_children
            .get(&parent_frn)
            .is_some_and(|v| v.contains(&slot))
    }

    /// Mark `slot` deleted and unlink it from `by_frn`.
    fn tombstone(&mut self, slot: u32) {
        let frn = self.entries[slot as usize].frn;
        self.entries[slot as usize].flags |= flags::DELETED;
        self.by_frn.remove(frn, slot);
        self.live -= 1;
        self.set_parent(slot, NO_PARENT);
        if self.entries[slot as usize].flags & flags::DIR != 0 {
            self.orphan_children_of(slot);
        }
    }

    /// A directory slot was removed: every entry below it can no longer reach
    /// the root. Detach its direct children (filed under the directory's FRN,
    /// so a re-insert of that FRN, e.g. a rename, adopts them) and flag the
    /// rest of the subtree. Skipped when the directory has no children.
    fn orphan_children_of(&mut self, dead: u32) {
        if self.child_count[dead as usize] == 0 {
            return;
        }
        let key = self.entries[dead as usize].frn;
        let mut links: Vec<(u32, u32)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.parent != NO_PARENT && e.flags & flags::DELETED == 0)
            .map(|(i, e)| (e.parent, i as u32))
            .collect();
        links.sort_unstable();
        let kids_of = |p: u32| {
            let lo = links.partition_point(|l| l.0 < p);
            let hi = links.partition_point(|l| l.0 <= p);
            links[lo..hi].iter().map(|l| l.1).collect::<Vec<u32>>()
        };
        self.relinks += 1;
        let direct = kids_of(dead);
        let mut descend: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut stack: Vec<u32> = direct.clone();
        while let Some(s) = stack.pop() {
            let kids = kids_of(s);
            stack.extend(kids.iter().copied());
            descend.push((s, kids));
        }
        for k in direct {
            self.set_parent(k, NO_PARENT);
            self.entries[k as usize].flags |= flags::ORPHAN;
            self.pending_children.entry(key).or_default().push(k);
        }
        for (s, kids) in descend {
            let s_frn = self.entries[s as usize].frn;
            for k in kids {
                if self.entries[k as usize].flags & flags::ORPHAN == 0 {
                    self.entries[k as usize].flags |= flags::ORPHAN;
                    self.pending_children.entry(s_frn).or_default().push(k);
                }
            }
        }
    }

    /// The new directory `dir` becomes the parent of every orphan recorded
    /// under its FRN. If `dir` itself reaches the root, those orphans and
    /// their orphaned descendants become reachable too.
    fn adopt_pending(&mut self, dir: u32) {
        let key = self.entries[dir as usize].frn;
        let relink: Vec<u32> = self
            .pending_children
            .get(&key)
            .map(|kids| {
                kids.iter()
                    .copied()
                    .filter(|&k| k != dir && self.entries[k as usize].flags & flags::DELETED == 0)
                    .collect()
            })
            .unwrap_or_default();
        for k in relink {
            self.set_parent(k, dir);
            self.relinks += 1;
        }
        if !self.is_reachable(dir) {
            return; // the kids stay pending until `dir`'s own parent arrives
        }
        let mut queue = vec![dir];
        while let Some(s) = queue.pop() {
            if self.entries[s as usize].flags & flags::DIR == 0 {
                continue;
            }
            let Some(kids) = self.pending_children.remove(&self.entries[s as usize].frn) else {
                continue;
            };
            for k in kids {
                if k == dir || self.entries[k as usize].flags & flags::DELETED != 0 {
                    continue;
                }
                self.set_parent(k, s);
                self.entries[k as usize].flags &= !flags::ORPHAN;
                self.relinks += 1;
                queue.push(k);
            }
        }
    }
}

/// Flags derived from a scanner's attributes.
const META_FLAGS: u16 = flags::DIR | flags::HIDDEN | flags::SYSTEM;

fn meta_flags(is_dir: bool, attrs: u32) -> u16 {
    let mut f = 0u16;
    if is_dir {
        f |= flags::DIR;
    }
    if attrs & ATTR_HIDDEN != 0 {
        f |= flags::HIDDEN;
    }
    if attrs & ATTR_SYSTEM != 0 {
        f |= flags::SYSTEM;
    }
    f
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
    use crate::model::{FsKind, Meta, RawEntry, VolumeInfo};

    fn vol() -> VolumeInfo {
        VolumeInfo {
            serial: 0xABCD_0001,
            root: "C:\\".to_string(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        }
    }

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool) -> RawEntry {
        RawEntry {
            frn,
            parent_frn: parent,
            name: name.to_string(),
            is_dir,
            size: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        }
    }

    #[test]
    fn reserved_room_takes_inserts_without_reallocating() {
        let mut ix = VolumeIndex::build(vol(), vec![raw(5, 5, ".", true)]);
        ix.reserve(100);
        assert!(ix.spare_capacity() >= 100);
        let entries = ix.entries.as_ptr();
        let cells = ix.by_frn.cells.as_ptr();
        for i in 0..100 {
            ix.insert(raw(100 + i, 5, &format!("f{i}"), false));
        }
        assert_eq!(ix.entries.as_ptr(), entries);
        assert_eq!(ix.by_frn.cells.as_ptr(), cells);
        assert_eq!(ix.live_len(), 101);
    }

    #[test]
    fn builds_paths() {
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "Users", true),
                raw(31, 30, "Siti", true),
                raw(40, 31, "Laporan LNPT.docx", false),
            ],
        );
        let i = ix.find(40)[0];
        assert_eq!(ix.full_path(i), r"C:\Users\Siti\Laporan LNPT.docx");
        assert_eq!(ix.full_path(ix.find(5)[0]), r"C:\");
        assert_eq!(ix.live_len(), 4);
    }
    #[test]
    fn unicode_lowercase() {
        let ix = VolumeIndex::build(
            vol(),
            vec![raw(5, 5, ".", true), raw(9, 5, "ÉCOLE 日本 😀.TXT", false)],
        );
        assert_eq!(ix.lower_name(ix.find(9)[0]), "école 日本 😀.txt");
        assert_eq!(ix.name(ix.find(9)[0]), "ÉCOLE 日本 😀.TXT");
    }
    #[test]
    fn orphan_not_searchable() {
        let ix = VolumeIndex::build(
            vol(),
            vec![raw(5, 5, ".", true), raw(50, 999, "lost.txt", false)],
        );
        let i = ix.find(50)[0];
        assert!(!ix.is_searchable(i));
    }
    #[test]
    fn parent_cycle_terminates() {
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(60, 61, "a", true),
                raw(61, 60, "b", true),
            ],
        );
        let p = ix.full_path(ix.find(60)[0]); // must return, not hang
        assert!(p.ends_with("a"));
        assert!(!ix.is_searchable(ix.find(60)[0]));
    }
    #[test]
    fn hard_links_are_separate_entries() {
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "A", true),
                raw(31, 5, "B", true),
                raw(70, 30, "x.txt", false),
                raw(70, 31, "y.txt", false),
            ],
        );
        assert_eq!(ix.find(70).len(), 2);
    }
    fn base() -> VolumeIndex {
        VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "Users", true),
                raw(31, 30, "Siti", true),
                raw(40, 31, "Laporan LNPT.docx", false),
            ],
        )
    }
    fn with_hardlink() -> VolumeIndex {
        VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "A", true),
                raw(31, 5, "B", true),
                raw(70, 30, "x.txt", false),
                raw(70, 31, "y.txt", false),
            ],
        )
    }

    #[test]
    fn every_index_object_has_its_own_relink_range() {
        let a = VolumeIndex::build(vol(), vec![raw(5, 5, ".", true)]);
        let b = VolumeIndex::build(vol(), vec![raw(5, 5, ".", true)]);
        let c = a.clone();
        assert_ne!(a.relinks(), b.relinks());
        assert_ne!(a.relinks(), c.relinks());
        assert_ne!(b.relinks(), c.relinks());
    }

    #[test]
    fn relinks_count_moves_of_existing_entries_only() {
        let mut ix = base();
        let r0 = ix.relinks();
        // New files and folders, and removing files or empty folders, move
        // nothing that was there.
        ix.insert(raw(80, 31, "baru.pdf", false));
        ix.insert(raw(81, 30, "Kosong", true));
        ix.remove_frn(80);
        ix.remove_frn(81);
        ix.insert(raw(82, 999, "yatim.txt", false)); // a new orphan
        assert_eq!(ix.relinks(), r0);
        // Removing a folder with entries detaches them.
        ix.remove_frn(31);
        let r1 = ix.relinks();
        assert!(r1 > r0);
        // Re-inserting it (a rename) adopts them.
        ix.insert(raw(31, 30, "Siti Baru", true));
        let r2 = ix.relinks();
        assert!(r2 > r1);
        assert_eq!(
            ix.full_path(ix.find(40)[0]),
            r"C:\Users\Siti Baru\Laporan LNPT.docx"
        );
        // The orphan's parent arriving adopts it.
        ix.insert(raw(999, 5, "Ibu", true));
        let r3 = ix.relinks();
        assert!(r3 > r2);
        // Compacting renumbers every slot.
        ix.compact();
        assert!(ix.relinks() > r3);
    }
    #[test]
    fn insert_then_find_path() {
        let mut ix = base();
        let i = ix.insert(raw(80, 30, "baru.pdf", false));
        assert_eq!(ix.full_path(i), r"C:\Users\baru.pdf");
        assert_eq!(ix.live_len(), 5);
    }
    #[test]
    fn orphan_adopted_when_parent_arrives() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![raw(5, 5, ".", true), raw(91, 90, "anak.txt", false)],
        );
        ix.insert(raw(90, 5, "Ibu", true));
        let i = ix.find(91)[0];
        assert!(ix.is_searchable(i));
        assert_eq!(ix.full_path(i), r"C:\Ibu\anak.txt");
    }
    #[test]
    fn orphan_grandchild_searchable_after_missing_parent_inserted() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(91, 90, "anak", true),
                raw(92, 91, "cucu.txt", false),
            ],
        );
        assert!(!ix.is_searchable(ix.find(92)[0]));
        ix.insert(raw(90, 5, "Ibu", true));
        assert!(ix.is_searchable(ix.find(91)[0]));
        let g = ix.find(92)[0];
        assert!(ix.is_searchable(g));
        assert_eq!(ix.full_path(g), r"C:\Ibu\anak\cucu.txt");
    }
    #[test]
    fn orphan_chain_adopted_in_two_steps() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![raw(5, 5, ".", true), raw(92, 91, "cucu.txt", false)],
        );
        ix.insert(raw(91, 90, "anak", true)); // still orphan: 90 is missing
        assert!(!ix.is_searchable(ix.find(91)[0]));
        assert!(!ix.is_searchable(ix.find(92)[0]));
        ix.insert(raw(90, 5, "Ibu", true));
        assert_eq!(ix.full_path(ix.find(92)[0]), r"C:\Ibu\anak\cucu.txt");
        assert!(ix.is_searchable(ix.find(92)[0]));
    }
    #[test]
    fn orphan_of_non_directory_parent_adopted_when_dir_arrives() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(90, 5, "fail.txt", false),
                raw(91, 90, "anak.txt", false),
            ],
        );
        assert!(!ix.is_searchable(ix.find(91)[0]));
        ix.insert(raw(90, 5, "Ibu", true));
        assert!(ix.is_searchable(ix.find(91)[0]));
        assert_eq!(ix.full_path(ix.find(91)[0]), r"C:\Ibu\anak.txt");
    }
    #[test]
    fn cycle_member_adopted_when_cycle_broken_by_insert() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(60, 61, "a", true),
                raw(61, 60, "b", true),
            ],
        );
        ix.insert(raw(60, 5, "baru", true)); // a recreated dir 60 under the root
        assert!(ix.is_searchable(ix.find(61)[0]));
        assert_eq!(ix.full_path(ix.find(61)[0]), r"C:\baru\b");
    }
    #[test]
    fn insert_orphan_stays_hidden() {
        let mut ix = base();
        let i = ix.insert(raw(81, 999, "hilang.txt", false));
        assert!(!ix.is_searchable(i));
        assert_eq!(ix.live_len(), 5);
    }
    #[test]
    fn full_path_stops_at_cycle_for_orphan_hanging_off_it() {
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(60, 61, "a", true),
                raw(61, 60, "b", true),
                raw(62, 60, "orphan.txt", false),
            ],
        );
        let i = ix.find(62)[0];
        assert!(!ix.is_searchable(i));
        // Each slot appears once: no 4096-step walk repeating "a" and "b".
        assert_eq!(ix.full_path(i), r"C:\b\a\orphan.txt");
    }
    #[test]
    fn remove_one_hard_link_keeps_other() {
        let mut ix = with_hardlink(); // frn 70 at A\x.txt and B\y.txt
        assert!(ix.remove_link(70, 30, "X.TXT"));
        assert_eq!(ix.iter_live().filter(|&i| ix.entry(i).frn == 70).count(), 1);
        assert_eq!(ix.find(70).len(), 1);
        assert_eq!(ix.full_path(ix.find(70)[0]), r"C:\B\y.txt");
        assert_eq!(ix.live_len(), 4);
    }
    #[test]
    fn remove_link_misses_return_false() {
        let mut ix = with_hardlink();
        assert!(!ix.remove_link(70, 31, "x.txt")); // right name, wrong parent
        assert!(!ix.remove_link(70, 30, "nope.txt"));
        assert!(!ix.remove_link(12345, 30, "x.txt"));
        assert_eq!(ix.live_len(), 5);
    }
    #[test]
    fn remove_link_of_orphan_with_missing_parent() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![raw(5, 5, ".", true), raw(50, 999, "lost.txt", false)],
        );
        assert!(ix.remove_link(50, 999, "LOST.txt"));
        assert_eq!(ix.live_len(), 1);
    }
    #[test]
    fn remove_last_link_clears_frn() {
        let mut ix = with_hardlink();
        assert!(ix.remove_link(70, 30, "x.txt"));
        assert!(ix.remove_link(70, 31, "y.txt"));
        assert!(ix.find(70).is_empty());
    }
    #[test]
    fn remove_frn_removes_all_links() {
        let mut ix = with_hardlink();
        assert_eq!(ix.remove_frn(70), 2);
        assert_eq!(ix.remove_frn(70), 0);
        assert_eq!(ix.live_len(), 3);
        assert_eq!(ix.slots(), 5); // tombstones keep their slots
    }
    #[test]
    fn update_meta_all_links() {
        let mut ix = with_hardlink();
        ix.update_meta(
            70,
            &Meta {
                size: 42,
                mtime: 7,
                ctime: 6,
                attrs: 0,
                is_dir: false,
            },
        );
        assert!(ix.find(70).iter().all(|&i| ix.entry(i).size == 42));
    }
    #[test]
    fn update_meta_sets_attr_flags_and_keeps_state() {
        let mut ix = with_hardlink();
        ix.update_meta(
            70,
            &Meta {
                size: 1,
                mtime: 2,
                ctime: 3,
                attrs: ATTR_HIDDEN | ATTR_SYSTEM,
                is_dir: false,
            },
        );
        let e = ix.entry(ix.find(70)[0]);
        assert_eq!((e.mtime, e.ctime), (2, 3));
        assert_eq!(
            e.flags & (flags::HIDDEN | flags::SYSTEM),
            flags::HIDDEN | flags::SYSTEM
        );
        ix.update_meta(
            70,
            &Meta {
                size: 1,
                mtime: 2,
                ctime: 3,
                attrs: 0,
                is_dir: false,
            },
        );
        assert_eq!(
            ix.entry(ix.find(70)[0]).flags & (flags::HIDDEN | flags::SYSTEM),
            0
        );
    }
    #[test]
    fn compact_preserves_paths() {
        let mut ix = base();
        ix.remove_frn(40);
        ix.compact();
        assert_eq!(ix.slots() as usize, ix.live_len());
        assert_eq!(ix.full_path(ix.find(31)[0]), r"C:\Users\Siti");
    }
    #[test]
    fn compact_remaps_after_front_removal() {
        let mut ix = base();
        ix.insert(raw(80, 30, "baru.pdf", false));
        ix.remove_frn(31);
        ix.remove_frn(40); // children of 31 first, then 31 itself is gone
        ix.compact();
        assert_eq!(ix.live_len(), 3);
        assert_eq!(ix.slots(), 3);
        assert_eq!(ix.full_path(ix.find(80)[0]), r"C:\Users\baru.pdf");
        assert_eq!(ix.name(ix.find(80)[0]), "baru.pdf");
        assert_eq!(ix.lower_name(ix.find(30)[0]), "users");
        assert_eq!(ix.iter_live().count(), 3);
    }
    #[test]
    fn compact_keeps_orphans_adoptable() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(9, 5, "x.txt", false),
                raw(91, 90, "anak", true),
                raw(92, 91, "cucu.txt", false),
            ],
        );
        ix.remove_frn(9);
        ix.compact();
        assert!(!ix.is_searchable(ix.find(92)[0]));
        ix.insert(raw(90, 5, "Ibu", true));
        assert_eq!(ix.full_path(ix.find(92)[0]), r"C:\Ibu\anak\cucu.txt");
        assert!(ix.is_searchable(ix.find(92)[0]));
    }
    #[test]
    fn compact_orphans_children_of_removed_directory() {
        let mut ix = base();
        ix.remove_frn(31); // dir removed, its child 40 left behind
        ix.compact();
        assert!(!ix.is_searchable(ix.find(40)[0]));
        ix.insert(raw(31, 30, "Siti", true)); // the directory comes back
        assert!(ix.is_searchable(ix.find(40)[0]));
        assert_eq!(
            ix.full_path(ix.find(40)[0]),
            r"C:\Users\Siti\Laporan LNPT.docx"
        );
    }
    #[test]
    fn live_len_tracks_insert_remove_compact() {
        let mut ix = base();
        assert_eq!(ix.live_len(), 4);
        ix.insert(raw(80, 30, "a", false));
        ix.insert(raw(81, 30, "b", false));
        assert_eq!(ix.live_len(), 6);
        ix.remove_frn(80);
        assert_eq!(ix.live_len(), 5);
        assert_eq!(ix.iter_live().count(), 5);
        ix.compact();
        assert_eq!(ix.live_len(), 5);
        assert_eq!(ix.slots(), 5);
        assert_eq!(ix.iter_live().count(), 5);
    }
    #[test]
    fn directory_rename_keeps_children_reachable() {
        let mut ix = base();
        // Rename C:\Users\Siti -> C:\Pengguna\Siti2 (new parent dir first, then the move).
        ix.insert(raw(32, 5, "Pengguna", true));
        assert!(ix.remove_link(31, 30, "siti"));
        ix.insert(raw(31, 32, "Siti2", true));
        let f = ix.find(40)[0];
        assert!(ix.is_searchable(f));
        assert_eq!(ix.full_path(f), r"C:\Pengguna\Siti2\Laporan LNPT.docx");
        ix.compact();
        let f = ix.find(40)[0];
        assert!(ix.is_searchable(f));
        assert_eq!(ix.full_path(f), r"C:\Pengguna\Siti2\Laporan LNPT.docx");
        assert_eq!(ix.live_len(), ix.slots() as usize);
    }
    #[test]
    fn directory_removal_orphans_whole_subtree_until_readded() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "Users", true),
                raw(31, 30, "Siti", true),
                raw(32, 31, "Dalam", true),
                raw(40, 32, "a.txt", false),
                raw(41, 31, "b.txt", false),
            ],
        );
        ix.remove_frn(31);
        for f in [32, 40, 41] {
            assert!(!ix.is_searchable(ix.find(f)[0]), "frn {f}");
        }
        assert!(ix.is_searchable(ix.find(30)[0]));
        ix.insert(raw(31, 30, "Siti", true));
        for f in [32, 40, 41] {
            assert!(ix.is_searchable(ix.find(f)[0]), "frn {f}");
        }
        assert_eq!(ix.full_path(ix.find(40)[0]), r"C:\Users\Siti\Dalam\a.txt");
    }
    #[test]
    fn removing_childless_or_emptied_directory_is_cheap_path() {
        let mut ix = base();
        ix.remove_frn(40); // child first
        ix.remove_frn(31); // now childless: nothing to orphan
        assert!(ix.is_searchable(ix.find(30)[0]));
        assert_eq!(ix.live_len(), 2);
    }
    #[test]
    fn insert_same_link_returns_existing_slot() {
        let mut ix = base();
        let a = ix.insert(raw(80, 30, "Baru.pdf", false));
        let b = ix.insert(raw(80, 30, "baru.PDF", false));
        assert_eq!(a, b);
        assert_eq!(ix.live_len(), 5);
        let c = ix.insert(raw(80, 31, "baru.pdf", false)); // different parent: a second link
        assert_ne!(a, c);
        assert_eq!(ix.find(80).len(), 2);
        assert_eq!(ix.insert(raw(5, 5, ".", true)), ix.find(5)[0]);
    }
    #[test]
    fn remove_link_of_orphan_uses_parent_key() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(50, 999, "lost.txt", false),
                raw(51, 998, "lost.txt", false),
            ],
        );
        assert!(!ix.remove_link(50, 998, "lost.txt"));
        assert!(ix.remove_link(51, 998, "lost.txt"));
        assert_eq!(ix.live_len(), 2);
    }
    #[test]
    fn insert_revives_removed_root() {
        let mut ix = base();
        ix.remove_frn(5);
        assert!(!ix.is_searchable(ix.find(40)[0]));
        let r = ix.insert(raw(5, 5, ".", true));
        assert_eq!(ix.find(5).as_slice(), &[r]);
        assert_eq!(ix.entry(r).flags & flags::DELETED, 0);
        assert_eq!(ix.live_len(), 4);
        assert!(ix.is_searchable(ix.find(40)[0]));
        assert_eq!(
            ix.full_path(ix.find(40)[0]),
            r"C:\Users\Siti\Laporan LNPT.docx"
        );
    }
    #[test]
    fn long_path_over_260() {
        let mut v = vec![raw(5, 5, ".", true)];
        for d in 0..40u64 {
            v.push(raw(
                100 + d,
                if d == 0 { 5 } else { 99 + d },
                "folder_dua_puluh",
                true,
            ));
        }
        let ix = VolumeIndex::build(vol(), v);
        assert!(ix.full_path(ix.find(139)[0]).len() > 260);
    }
}
