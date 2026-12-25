//! Privacy filter (spec 7.10): marks the index slots under hidden folders.

use std::collections::HashMap;

use fixedbitset::FixedBitSet;

use crate::index::VolumeIndex;
use crate::model::NO_PARENT;

// Per-slot memo. Any other value is `node << 1 | hidden`: the slot's path
// matches that `PrefixTrie` node, and a rule further down may still change
// whether what is below it is hidden.
/// Not resolved yet.
const UNKNOWN: u32 = u32::MAX;
/// On the chain being resolved; meeting it again means a parent cycle.
const PENDING: u32 = u32::MAX - 1;
/// Hidden, and so is everything below.
const HIDDEN: u32 = u32::MAX - 2;
/// Visible, and so is everything below.
const SHOWN: u32 = u32::MAX - 3;

fn is_hidden(state: u32) -> bool {
    state == HIDDEN || (state < SHOWN && state & 1 == 1)
}

/// The rules as a tree of lowercased path components; node 0 is empty.
struct PrefixTrie {
    nodes: Vec<TrieNode>,
}

#[derive(Default)]
struct TrieNode {
    children: HashMap<String, u32>,
    /// `Some(true)` hides from here down, `Some(false)` shows.
    hides: Option<bool>,
}

impl PrefixTrie {
    fn new(hide: &[String], allow: &[String]) -> Self {
        let mut trie = PrefixTrie {
            nodes: vec![TrieNode::default()],
        };
        // `allow` goes last, so that it wins for a path in both lists.
        for (prefixes, hides) in [(hide, true), (allow, false)] {
            for prefix in prefixes {
                trie.add(prefix, hides);
            }
        }
        trie
    }

    fn add(&mut self, prefix: &str, hides: bool) {
        let lower = prefix.to_lowercase();
        let mut at = 0usize;
        for part in lower.trim_end_matches('\\').split('\\') {
            let next = self.nodes.len() as u32;
            let child = *self.nodes[at]
                .children
                .entry(part.to_string())
                .or_insert(next);
            if child == next {
                self.nodes.push(TrieNode::default());
            }
            at = child as usize;
        }
        self.nodes[at].hides = Some(hides);
    }

    /// The state of a path that matches `node`, below a folder that was
    /// hidden or not.
    fn state(&self, node: u32, above_hidden: bool) -> u32 {
        let n = &self.nodes[node as usize];
        let hidden = n.hides.unwrap_or(above_hidden);
        match (n.children.is_empty(), hidden) {
            (false, _) => node << 1 | u32::from(hidden),
            (true, true) => HIDDEN,
            (true, false) => SHOWN,
        }
    }

    /// The state of the child `name` of a path in state `parent`.
    fn step(&self, parent: u32, name: &str) -> u32 {
        if parent == HIDDEN || parent == SHOWN {
            return parent;
        }
        let hidden = is_hidden(parent);
        match self.nodes[(parent >> 1) as usize].children.get(name) {
            Some(&child) => self.state(child, hidden),
            None if hidden => HIDDEN,
            None => SHOWN,
        }
    }
}

/// The rules of [`hidden_subtrees`], applied to one full path: whether a
/// path is hidden by `hide` and not shown again by `allow`. For checking a
/// single path when the index may have changed since its set was computed
/// (a folder moved into a hidden one keeps its slots).
pub struct PathRules {
    trie: PrefixTrie,
}

impl PathRules {
    pub fn new(hide: &[String], allow: &[String]) -> Self {
        PathRules {
            trie: PrefixTrie::new(hide, allow),
        }
    }

    /// Whether `path` (a full path, any case, trailing backslash ignored)
    /// is hidden.
    pub fn hides(&self, path: &str) -> bool {
        let lower = path.to_lowercase();
        let state = lower
            .trim_end_matches('\\')
            .split('\\')
            .fold(self.trie.state(0, false), |s, part| self.trie.step(s, part));
        is_hidden(state)
    }
}

/// The slots of `ix` to hide, as a set of `ix.slots()` bits for
/// `SearchOptions::hidden`: those whose full path equals one of `prefixes` or
/// lies below it, except at or below a path in `allow`. Where both lists
/// cover a path the longer entry wins, and `allow` wins a tie.
///
/// Entries are full paths, compared case-insensitively by whole components;
/// a trailing backslash is ignored. Slots that do not reach the root
/// (deleted, orphaned or in a parent cycle) are left unmarked, as search never
/// shows them. The set describes the index as it is now: recompute it after
/// the index changes.
pub fn hidden_subtrees(ix: &VolumeIndex, prefixes: &[String], allow: &[String]) -> FixedBitSet {
    let slots = ix.slots();
    let mut hidden = FixedBitSet::with_capacity(slots as usize);
    let (false, Some(root)) = (prefixes.is_empty(), ix.root_slot()) else {
        return hidden;
    };
    let trie = PrefixTrie::new(prefixes, allow);
    let mut state = vec![UNKNOWN; slots as usize];
    state[root as usize] = root_state(ix, &trie);
    let mut chain = Vec::new();
    for start in 0..slots {
        if is_hidden(resolve(ix, &trie, &mut state, &mut chain, start)) {
            hidden.insert(start as usize);
        }
    }
    hidden
}

/// [`hidden_subtrees`] for an index that only gained slots since `old` was
/// computed from it with the same rules: `old`'s bits, and the new slots'
/// worked out from their own paths, in time linear in the new slots (and
/// their depth), not in the whole index.
///
/// Right only while no slot `old` covers changed its parent or became
/// reachable ([`VolumeIndex::relinks`] unchanged), so that each old slot
/// keeps its path. A smaller index than `old` gets a full recompute.
pub fn extend_hidden_subtrees(
    ix: &VolumeIndex,
    prefixes: &[String],
    allow: &[String],
    old: &FixedBitSet,
) -> FixedBitSet {
    let slots = ix.slots() as usize;
    if old.len() > slots {
        return hidden_subtrees(ix, prefixes, allow);
    }
    let mut hidden = old.clone();
    hidden.grow(slots);
    let (false, Some(root)) = (prefixes.is_empty(), ix.root_slot()) else {
        return hidden;
    };
    let trie = PrefixTrie::new(prefixes, allow);
    // Only the new slots and their ancestors are resolved.
    let mut state: HashMap<u32, u32> = HashMap::from([(root, root_state(ix, &trie))]);
    let mut chain = Vec::new();
    for start in old.len() as u32..slots as u32 {
        if is_hidden(resolve(ix, &trie, &mut state, &mut chain, start)) {
            hidden.insert(start as usize);
        }
    }
    hidden
}

/// The state of the root, whose path is the volume root, e.g. `C:\`.
fn root_state(ix: &VolumeIndex, trie: &PrefixTrie) -> u32 {
    let volume = ix.info().root.to_lowercase();
    volume
        .trim_end_matches('\\')
        .split('\\')
        .fold(trie.state(0, false), |s, part| trie.step(s, part))
}

/// Per-slot states, all of them or only those looked at.
trait Memo {
    fn get(&self, slot: u32) -> u32;
    fn set(&mut self, slot: u32, state: u32);
}

impl Memo for Vec<u32> {
    fn get(&self, slot: u32) -> u32 {
        self[slot as usize]
    }

    fn set(&mut self, slot: u32, state: u32) {
        self[slot as usize] = state;
    }
}

impl Memo for HashMap<u32, u32> {
    fn get(&self, slot: u32) -> u32 {
        self.get(&slot).copied().unwrap_or(UNKNOWN)
    }

    fn set(&mut self, slot: u32, state: u32) {
        self.insert(slot, state);
    }
}

/// The state of `start`, resolving its unknown ancestors on the way.
/// Each slot is put on `chain` once, so resolving every slot is linear in
/// their number even for deep trees, and ends on parent cycles.
fn resolve(
    ix: &VolumeIndex,
    trie: &PrefixTrie,
    state: &mut impl Memo,
    chain: &mut Vec<u32>,
    start: u32,
) -> u32 {
    let mut cur = start;
    let mut above = loop {
        match state.get(cur) {
            UNKNOWN => {}
            PENDING => break SHOWN,
            known => break known,
        }
        state.set(cur, PENDING);
        chain.push(cur);
        cur = ix.entry(cur).parent;
        if cur == NO_PARENT {
            break SHOWN;
        }
    };
    while let Some(slot) = chain.pop() {
        above = trie.step(above, ix.lower_name(slot));
        state.set(slot, above);
    }
    state.get(start)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::model::{FsKind, RawEntry, VolumeInfo};

    fn vol() -> VolumeInfo {
        VolumeInfo {
            serial: 1,
            root: "C:\\".to_string(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        }
    }

    fn raw(frn: u64, parent_frn: u64, name: &str, is_dir: bool) -> RawEntry {
        let name = name.to_string();
        RawEntry {
            frn,
            parent_frn,
            name,
            is_dir,
            size: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        }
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
        hidden_except(ix, prefixes, &[])
    }

    fn hidden_except(ix: &VolumeIndex, prefixes: &[&str], allow: &[&str]) -> Vec<String> {
        let owned = |l: &[&str]| l.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let (prefixes, allow) = (owned(prefixes), owned(allow));
        let set = hidden_subtrees(ix, &prefixes, &allow);
        assert_eq!(set.len(), ix.slots() as usize);
        let mut out: Vec<String> = set.ones().map(|i| ix.full_path(i as u32)).collect();
        out.sort();
        out
    }

    /// The searchable slots of `bits`.
    fn searchable_ones(ix: &VolumeIndex, bits: &FixedBitSet) -> Vec<u32> {
        (0..ix.slots())
            .filter(|&s| ix.is_searchable(s) && bits.contains(s as usize))
            .collect()
    }

    #[test]
    fn extending_a_mask_matches_recomputing_it() {
        let hide = vec![r"c:\users\ali".to_string(), r"c:\users".to_string()];
        let allow = vec![r"c:\users\élise".to_string()];
        let mut ix = users();
        let old = hidden_subtrees(&ix, &hide, &allow);
        let relinks = ix.relinks();
        // New entries in hidden, allowed and plain folders, a new folder
        // with a child, a new orphan, and removed entries.
        let added = [
            raw(30, 12, "baru.txt", false),
            raw(31, 17, "élise.txt", false),
            raw(32, 5, "Data", true),
            raw(33, 32, "d.txt", false),
            raw(34, 10, "Abu", true),
            raw(35, 34, "e.txt", false),
            raw(36, 999, "yatim.txt", false),
            raw(37, 17, "Projek", true),
            raw(38, 37, "f.txt", false),
        ];
        for r in added {
            ix.insert(r);
        }
        ix.remove_frn(15);
        ix.remove_frn(33);
        assert_eq!(ix.relinks(), relinks, "nothing moved");
        let extended = extend_hidden_subtrees(&ix, &hide, &allow, &old);
        let fresh = hidden_subtrees(&ix, &hide, &allow);
        assert_eq!(extended.len(), ix.slots() as usize);
        assert_eq!(
            searchable_ones(&ix, &extended),
            searchable_ones(&ix, &fresh)
        );
        // Old slots keep their bits.
        assert!(old.ones().all(|s| extended.contains(s)));
        // Hidden: everything in Users but Élise's folder.
        let paths: Vec<String> = searchable_ones(&ix, &extended)
            .into_iter()
            .map(|s| ix.full_path(s))
            .collect();
        assert!(
            paths.contains(&r"C:\Users\Abu\e.txt".to_string()),
            "{paths:?}"
        );
        assert!(!paths.iter().any(|p| p.contains("lise")), "{paths:?}");
        assert!(!paths.contains(&r"C:\Data".to_string()));
    }

    #[test]
    fn extending_matches_recomputing_over_random_changes() {
        use crate::testing::{Rng, random_rules, random_step};
        for seed in 1..=8u64 {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
            let (hide, allow) = random_rules(&mut rng);
            let mut ix = VolumeIndex::build(vol(), vec![raw(5, 5, ".", true)]);
            let mut next_frn = 100;
            let mut ghosts = Vec::new();
            // What the engine keeps: a mask, and the count it was made at.
            let mut mask = hidden_subtrees(&ix, &hide, &allow);
            let mut made_at = ix.relinks();
            let (mut extended, mut full, mut hidden_seen) = (0, 0, 0);
            for step in 0..700 {
                random_step(&mut rng, &mut ix, &mut next_frn, &mut ghosts);
                if ix.relinks() == made_at {
                    mask = extend_hidden_subtrees(&ix, &hide, &allow, &mask);
                    extended += 1;
                } else {
                    mask = hidden_subtrees(&ix, &hide, &allow);
                    made_at = ix.relinks();
                    full += 1;
                }
                let fresh = hidden_subtrees(&ix, &hide, &allow);
                hidden_seen += searchable_ones(&ix, &fresh).len();
                assert_eq!(
                    searchable_ones(&ix, &mask),
                    searchable_ones(&ix, &fresh),
                    "seed {seed}, step {step}, rules {hide:?} / {allow:?}"
                );
            }
            assert!(
                extended > 100 && full > 10,
                "seed {seed}: {extended} extended, {full} full"
            );
            assert!(hidden_seen > 0, "seed {seed}: the rules never hid anything");
        }
    }

    #[test]
    fn extending_with_nothing_new_keeps_the_mask() {
        let hide = vec![r"c:\users\ali".to_string()];
        let ix = users();
        let old = hidden_subtrees(&ix, &hide, &[]);
        assert_eq!(extend_hidden_subtrees(&ix, &hide, &[], &old), old);
        assert_eq!(
            extend_hidden_subtrees(&ix, &[], &[], &FixedBitSet::new()).count_ones(..),
            0
        );
    }

    const ALI: [&str; 3] = [
        r"C:\Users\Ali",
        r"C:\Users\Ali\Doc",
        r"C:\Users\Ali\Doc\a.txt",
    ];

    #[test]
    fn marks_the_folder_and_its_subtree_only() {
        assert_eq!(hidden(&users(), &[r"c:\users\ali"]), ALI);
    }

    #[test]
    fn multiple_prefixes() {
        assert_eq!(
            hidden(
                &users(),
                &[r"c:\users\ali", r"c:\users\siti", r"c:\users\ali\doc"]
            ),
            [ALI[0], ALI[1], ALI[2], r"C:\Users\Siti"]
        );
    }

    #[test]
    fn missing_prefix_marks_nothing() {
        let none: [&str; 0] = [];
        assert_eq!(
            hidden(&users(), &[r"c:\users\abu", r"d:\users\ali", ""]),
            none
        );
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
    fn allowed_prefix_is_unhidden_with_its_subtree() {
        assert_eq!(
            hidden_except(&users(), &[r"c:\users"], &[r"C:\Users\Ali\"]),
            [
                r"C:\Users",
                r"C:\Users\Alia",
                r"C:\Users\Alia\b.txt",
                r"C:\Users\Siti",
                r"C:\Users\Élise",
                r"C:\Users\Élise\c.txt",
            ]
        );
    }

    #[test]
    fn the_more_specific_rule_wins_and_allow_wins_a_tie() {
        let ix = users();
        let none: [&str; 0] = [];
        assert_eq!(
            hidden_except(&ix, &[r"c:\users\ali"], &[r"c:\users\ali"]),
            none
        );
        assert_eq!(hidden_except(&ix, &[r"c:\users\ali"], &[r"c:\users"]), ALI);
        assert_eq!(
            hidden_except(&ix, &[r"c:\users", r"c:\users\ali\doc"], &[r"c:\users\ali"])
                .iter()
                .filter(|p| p.contains(r"\Ali\"))
                .count(),
            2
        );
    }

    #[test]
    fn path_rules_agree_with_hidden_subtrees() {
        let ix = users();
        let cases: [(&[&str], &[&str]); 4] = [
            (&[r"c:\users\ali"], &[]),
            (&[r"c:\users"], &[r"C:\Users\Ali\"]),
            (&[r"c:\users", r"c:\users\ali\doc"], &[r"c:\users\ali"]),
            (&[r"C:\USERS\ÉLISE"], &[]),
        ];
        for (hide, allow) in cases {
            let owned = |l: &[&str]| l.iter().map(|p| p.to_string()).collect::<Vec<_>>();
            let (hide, allow) = (owned(hide), owned(allow));
            let set = hidden_subtrees(&ix, &hide, &allow);
            let rules = PathRules::new(&hide, &allow);
            for slot in ix.iter_live() {
                let path = ix.full_path(slot);
                assert_eq!(
                    rules.hides(&path),
                    set.contains(slot as usize),
                    "{path} {hide:?} {allow:?}"
                );
            }
        }
    }

    #[test]
    fn path_rules_ignore_case_and_trailing_backslash() {
        let rules = PathRules::new(&[r"c:\users\ali".into()], &[]);
        assert!(rules.hides(r"C:\USERS\ALI\"));
        assert!(rules.hides(r"C:\Users\Ali\x\y.txt"));
        assert!(!rules.hides(r"C:\Users\Alia\y.txt"));
        assert!(!rules.hides(r"C:\"));
        assert!(!PathRules::new(&[], &[]).hides(r"C:\Users\Ali"));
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
        let set = hidden_subtrees(&ix, &prefixes, &[]);
        let took = start.elapsed();
        assert_eq!(set.count_ones(..), TOTAL as usize - 1);
        assert!(took < Duration::from_secs(2), "took {took:?}");
    }
}
