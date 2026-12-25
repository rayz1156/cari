//! Compact FRN -> slot lookup.
//!
//! An open-addressing table of `u32` slot numbers. Keys are not stored: a
//! slot's FRN is read from the entry table, so each table cell costs 4 bytes
//! (a `HashMap<u64, SmallVec<..>>` costs several times that). A hard-linked
//! FRN simply occupies several cells, one per slot.

use smallvec::SmallVec;

use crate::model::Entry;

const EMPTY: u32 = u32::MAX;
const TOMB: u32 = u32::MAX - 1;
/// Cells per expected entry when sizing a fresh table.
const MIN_CELLS: usize = 8;

#[derive(Clone)]
pub(crate) struct FrnTable {
    pub(crate) cells: Vec<u32>,
    /// Non-`EMPTY` cells (live plus tombstones); bounds probe lengths.
    used: usize,
}

fn hash(frn: u64) -> usize {
    (frn.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize
}

impl FrnTable {
    /// A table sized for `n` entries at a load of about one half.
    pub(crate) fn with_capacity(n: usize) -> Self {
        let cells = (n.saturating_mul(2)).max(MIN_CELLS).next_power_of_two();
        FrnTable {
            cells: vec![EMPTY; cells],
            used: 0,
        }
    }

    /// Rebuild from every slot of `entries` that is not deleted.
    pub(crate) fn from_entries(entries: &[Entry], is_live: impl Fn(&Entry) -> bool) -> Self {
        let mut t = Self::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            if is_live(e) {
                t.insert(e.frn, i as u32, entries);
            }
        }
        t
    }

    fn mask(&self) -> usize {
        self.cells.len() - 1
    }

    /// Register `slot` (whose entry in `entries` must already hold `frn`).
    pub(crate) fn insert(&mut self, frn: u64, slot: u32, entries: &[Entry]) {
        if (self.used + 1) * 4 > self.cells.len() * 3 {
            self.grow(entries);
        }
        let mask = self.mask();
        let mut i = hash(frn) & mask;
        loop {
            let c = self.cells[i];
            if c == EMPTY {
                self.used += 1;
                self.cells[i] = slot;
                return;
            }
            if c == TOMB {
                self.cells[i] = slot;
                return;
            }
            i = (i + 1) & mask;
        }
    }

    /// Makes room for `more` further inserts without growing.
    pub(crate) fn reserve(&mut self, more: usize, entries: &[Entry]) {
        while (self.used + more) * 4 > self.cells.len() * 3 {
            self.grow(entries);
        }
    }

    /// Double the table and re-insert every registered slot. Tombstones are
    /// dropped.
    fn grow(&mut self, entries: &[Entry]) {
        let old = std::mem::take(&mut self.cells);
        self.cells = vec![EMPTY; (old.len() * 2).max(MIN_CELLS)];
        self.used = 0;
        let mask = self.mask();
        for slot in old.into_iter().filter(|&c| c != EMPTY && c != TOMB) {
            let mut i = hash(entries[slot as usize].frn) & mask;
            while self.cells[i] != EMPTY {
                i = (i + 1) & mask;
            }
            self.cells[i] = slot;
            self.used += 1;
        }
    }

    /// Every registered slot of `frn` (more than one for hard links), in
    /// unspecified order.
    pub(crate) fn find(&self, frn: u64, entries: &[Entry]) -> SmallVec<[u32; 2]> {
        let mask = self.mask();
        let mut out = SmallVec::new();
        let mut i = hash(frn) & mask;
        loop {
            let c = self.cells[i];
            if c == EMPTY {
                return out;
            }
            if c != TOMB && entries[c as usize].frn == frn {
                out.push(c);
            }
            i = (i + 1) & mask;
        }
    }

    /// Unregister `slot`. Its entry in `entries` must still hold `frn`.
    pub(crate) fn remove(&mut self, frn: u64, slot: u32) {
        let mask = self.mask();
        let mut i = hash(frn) & mask;
        loop {
            match self.cells[i] {
                EMPTY => return,
                c if c == slot => {
                    self.cells[i] = TOMB;
                    return;
                }
                _ => i = (i + 1) & mask,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(frn: u64) -> Entry {
        Entry {
            frn,
            parent: 0,
            name_off: 0,
            name_len: 0,
            lower_off: 0,
            lower_len: 0,
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
        }
    }

    #[test]
    fn hard_links_remove_and_reuse() {
        let entries: Vec<Entry> = [7, 7, 9].into_iter().map(entry).collect();
        let mut t = FrnTable::with_capacity(0);
        for (i, e) in entries.iter().enumerate() {
            t.insert(e.frn, i as u32, &entries);
        }
        assert_eq!(t.find(7, &entries).as_slice(), &[0, 1]);
        t.remove(7, 0);
        assert_eq!(t.find(7, &entries).as_slice(), &[1]);
        assert_eq!(t.find(9, &entries).as_slice(), &[2]);
        assert!(t.find(8, &entries).is_empty());
        t.insert(7, 0, &entries);
        assert_eq!(t.find(7, &entries).len(), 2);
    }

    #[test]
    fn grows_and_keeps_everything_findable() {
        let entries: Vec<Entry> = (0..1000u64).map(|i| entry(i * 4096)).collect();
        let mut t = FrnTable::with_capacity(0);
        for (i, e) in entries.iter().enumerate() {
            t.insert(e.frn, i as u32, &entries);
        }
        for (i, e) in entries.iter().enumerate() {
            assert_eq!(t.find(e.frn, &entries).as_slice(), &[i as u32]);
        }
        for i in (0..1000).step_by(2) {
            t.remove(entries[i].frn, i as u32);
        }
        for (i, e) in entries.iter().enumerate() {
            assert_eq!(t.find(e.frn, &entries).len(), usize::from(i % 2 == 1));
        }
    }

    #[test]
    fn churn_does_not_fill_the_table_with_tombstones() {
        let entries: Vec<Entry> = (0..64u64).map(entry).collect();
        let mut t = FrnTable::with_capacity(0);
        for _ in 0..10_000 {
            t.insert(1, 1, &entries);
            t.remove(1, 1);
        }
        assert!(t.find(1, &entries).is_empty());
        assert!(t.cells.len() <= 64);
    }
}
