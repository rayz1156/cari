//! Privacy filter (spec 7.10): marks the index slots under hidden folders.

use std::collections::HashMap;

use fixedbitset::FixedBitSet;

use crate::index::VolumeIndex;
use crate::model::NO_PARENT;

// Per-slot memo. Any other value is the `PrefixTrie` node matching the
// slot's path: visible, but something below it may still be hidden.
/// Not resolved yet.
const UNKNOWN: u32 = u32::MAX;
/// On the chain being resolved; meeting it again means a parent cycle.
const PENDING: u32 = u32::MAX - 1;
/// At or below a prefix.
const HIDDEN: u32 = u32::MAX - 2;
/// Visible, and nothing below it can be hidden.
const OFF: u32 = u32::MAX - 3;

/// The prefixes as a tree of lowercased path components; node 0 is empty.
struct PrefixTrie {
    nodes: Vec<TrieNode>,
}

#[derive(Default)]
struct TrieNode {
    children: HashMap<String, u32>,
    /// A prefix ends here.
    hides: bool,
}

impl PrefixTrie {
    fn new(prefixes: &[String]) -> Self {
        let mut trie = PrefixTrie { nodes: vec![TrieNode::default()] };
        for prefix in prefixes {
            let lower = prefix.to_lowercase();
            let mut at = 0usize;
            for part in lower.trim_end_matches('\\').split('\\') {
                let next = trie.nodes.len() as u32;
                let child = *trie.nodes[at].children.entry(part.to_string()).or_insert(next);
                if child == next {
                    trie.nodes.push(TrieNode::default());
                }
                at = child as usize;
            }
            trie.nodes[at].hides = true;
        }
        trie
    }

    /// The state of the child `name` of a path in state `parent`.
    fn step(&self, parent: u32, name: &str) -> u32 {
        if parent == HIDDEN || parent == OFF {
            return parent;
        }
        match self.nodes[parent as usize].children.get(name) {
            Some(&c) if self.nodes[c as usize].hides => HIDDEN,
            Some(&c) => c,
            None => OFF,
        }
    }
}

/// The slots of `ix` whose full path equals one of `prefixes` or lies below
/// it, as a set of `ix.slots()` bits for `SearchOptions::hidden`.
///
/// Prefixes are full paths, compared case-insensitively by whole components;
/// a trailing backslash is ignored. Slots that do not reach the root
/// (deleted, orphaned or in a parent cycle) are left unmarked, as search never
/// shows them. The set describes the index as it is now: recompute it after
/// the index changes.
pub fn hidden_subtrees(ix: &VolumeIndex, prefixes: &[String]) -> FixedBitSet {
    let slots = ix.slots();
    let mut hidden = FixedBitSet::with_capacity(slots as usize);
    let (false, Some(root)) = (prefixes.is_empty(), ix.root_slot()) else {
        return hidden;
    };
    let trie = PrefixTrie::new(prefixes);
    let mut state = vec![UNKNOWN; slots as usize];
    // The root's path is the volume root, e.g. `C:\`.
    let volume = ix.info().root.to_lowercase();
    state[root as usize] = volume
        .trim_end_matches('\\')
        .split('\\')
        .fold(0, |s, part| trie.step(s, part));

    // Each slot is put on `chain` once, so this is linear in `slots` even
    // for deep trees, and ends on parent cycles.
    let mut chain: Vec<u32> = Vec::new();
    for start in 0..slots {
        let mut cur = start;
        let mut above = loop {
            match state[cur as usize] {
                UNKNOWN => {}
                PENDING => break OFF,
                known => break known,
            }
            state[cur as usize] = PENDING;
            chain.push(cur);
            cur = ix.entry(cur).parent;
            if cur == NO_PARENT {
                break OFF;
            }
        };
        while let Some(slot) = chain.pop() {
            above = trie.step(above, ix.lower_name(slot));
            state[slot as usize] = above;
        }
        if state[start as usize] == HIDDEN {
            hidden.insert(start as usize);
        }
    }
    hidden
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::model::{FsKind, RawEntry, VolumeInfo};

    fn vol() -> VolumeInfo {
        VolumeInfo { serial: 1, root: "C:\\".to_string(), fs: FsKind::Ntfs, root_frn: 5 }
    }

    fn raw(frn: u64, parent_frn: u64, name: &str, is_dir: bool) -> RawEntry {
        let name = name.to_string();
        RawEntry { frn, parent_frn, name, is_dir, size: 0, mtime: 0, ctime: 0, attrs: 0 }
    }

    fn users() -> VolumeIndex {
        VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(10, 5, "Users", true),
                raw(11, 10, "Ali", true),
                raw(12, 11, "Doc", true),
                raw(13, 12, "a.txt", false),
                raw(14, 10, "Alia", true),
                raw(15, 14, "b.txt", false),
                raw(16, 10, "Siti", true),
                raw(17, 10, "Élise", true),
                raw(18, 17, "c.txt", false),
            ],
        )
    }

    /// Full paths of the marked slots, sorted.
    fn hidden(ix: &VolumeIndex, prefixes: &[&str]) -> Vec<String> {
        let prefixes: Vec<String> = prefixes.iter().map(|p| p.to_string()).collect();
        let set = hidden_subtrees(ix, &prefixes);
        assert_eq!(set.len(), ix.slots() as usize);
        let mut out: Vec<String> = set.ones().map(|i| ix.full_path(i as u32)).collect();
        out.sort();
        out
    }

    const ALI: [&str; 3] = [r"C:\Users\Ali", r"C:\Users\Ali\Doc", r"C:\Users\Ali\Doc\a.txt"];

    #[test]
    fn marks_the_folder_and_its_subtree_only() {
        assert_eq!(hidden(&users(), &[r"c:\users\ali"]), ALI);
    }

    #[test]
    fn multiple_prefixes() {
        assert_eq!(
            hidden(&users(), &[r"c:\users\ali", r"c:\users\siti", r"c:\users\ali\doc"]),
            [ALI[0], ALI[1], ALI[2], r"C:\Users\Siti"]
        );
    }

    #[test]
    fn missing_prefix_marks_nothing() {
        let none: [&str; 0] = [];
        assert_eq!(hidden(&users(), &[r"c:\users\abu", r"d:\users\ali", ""]), none);
        assert_eq!(hidden(&users(), &[]), none);
    }

    #[test]
    fn root_prefix_marks_everything() {
        let ix = users();
        for root in [r"c:", r"c:\", r"C:\"] {
            assert_eq!(hidden(&ix, &[root]).len(), ix.slots() as usize, "{root}");
        }
    }

    #[test]
    fn non_ascii_case_is_ignored() {
        assert_eq!(
            hidden(&users(), &[r"c:\users\élise"]),
            [r"C:\Users\Élise", r"C:\Users\Élise\c.txt"]
        );
        assert_eq!(hidden(&users(), &[r"C:\USERS\ÉLISE"]).len(), 2);
    }

    #[test]
    fn trailing_backslash_is_ignored() {
        assert_eq!(hidden(&users(), &["c:\\users\\ali\\"]), ALI);
    }

    #[test]
    fn broken_chains_and_tombstones_terminate_unmarked() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true),
                raw(10, 5, "Ali", true),
                raw(11, 10, "gone.txt", false),
                raw(60, 61, "a", true),
                raw(61, 60, "b", true),
                raw(62, 60, "under-cycle.txt", false),
                raw(70, 999, "orphan.txt", false),
            ],
        );
        ix.remove_frn(11);
        assert_eq!(hidden(&ix, &[r"c:\ali"]), [r"C:\Ali"]);
    }

    #[test]
    fn large_deep_index_is_linear() {
        // A deep chain with most files at the bottom: without memoisation
        // this is hundreds of millions of parent steps.
        const DEPTH: u64 = 1_000;
        const TOTAL: u64 = 200_000;
        let mut raws = vec![raw(5, 5, ".", true), raw(10, 5, "Ali", true)];
        let mut parent = 10;
        for frn in 100..100 + DEPTH {
            raws.push(raw(frn, parent, "d", true));
            parent = frn;
        }
        for frn in 10_000..10_000 + TOTAL - DEPTH - 2 {
            raws.push(raw(frn, parent, "f.txt", false));
        }
        let ix = VolumeIndex::build(vol(), raws);
        let prefixes = [r"c:\ali".to_string()];
        let start = Instant::now();
        let set = hidden_subtrees(&ix, &prefixes);
        let took = start.elapsed();
        assert_eq!(set.count_ones(..), TOTAL as usize - 1);
        assert!(took < Duration::from_millis(200), "took {took:?}");
    }
}
