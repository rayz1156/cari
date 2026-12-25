//! Random changes to an index, shared by the randomized tests here and in
//! the engine (feature `testing`). Not part of the API.

use crate::index::VolumeIndex;
use crate::model::{FsKind, RawEntry, VolumeInfo, flags};

/// The volume the random trees live on: `C:\`, root FRN 5.
pub fn vol() -> VolumeInfo {
    VolumeInfo {
        serial: 1,
        root: "C:\\".to_string(),
        fs: FsKind::Ntfs,
        root_frn: 5,
    }
}

/// An index holding only the root of [`vol`].
pub fn empty_index() -> VolumeIndex {
    VolumeIndex::build(vol(), vec![raw(5, 5, ".", true)])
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

/// A small xorshift generator, so the randomized tests repeat.
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn pick<'a>(&mut self, from: &'a [&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

pub const NAMES: [&str; 5] = ["Users", "Ali", "Élise", "ali", "x.txt"];

/// Random hide and allow rules, one or two components deep, made of
/// the names the random tree uses.
pub fn random_rules(rng: &mut Rng) -> (Vec<String>, Vec<String>) {
    let rule = |rng: &mut Rng| {
        let depth = 1 + rng.below(2);
        let parts: Vec<&str> = (0..depth).map(|_| rng.pick(&NAMES)).collect();
        format!(r"c:\{}", parts.join(r"\")).to_lowercase()
    };
    // At least one folder right under the root, so something is hidden.
    let first = format!(r"c:\{}", rng.pick(&NAMES[..4])).to_lowercase();
    let hide = std::iter::once(first)
        .chain((0..rng.below(3)).map(|_| rule(rng)))
        .collect();
    let allow = (0..rng.below(2)).map(|_| rule(rng)).collect();
    (hide, allow)
}

/// One random change to `ix`, of the kinds live updates make: a file or
/// folder inserted, a file, an empty folder or a folder with entries
/// removed, a rename (removed and inserted again under the same FRN,
/// maybe elsewhere), the missing parent of orphans created, or a
/// compaction.
/// `ghosts`: FRNs of folders that entries name as parent but that are
/// not in the index (removed folders, folders not seen yet).
pub fn random_step(rng: &mut Rng, ix: &mut VolumeIndex, next_frn: &mut u64, ghosts: &mut Vec<u64>) {
    let live: Vec<u32> = (0..ix.slots())
        .filter(|&s| ix.entry(s).flags & flags::DELETED == 0 && s != ix.root_slot().unwrap())
        .collect();
    let dirs: Vec<u64> = std::iter::once(5)
        .chain(
            live.iter()
                .filter(|&&s| ix.entry(s).flags & flags::DIR != 0)
                .map(|&s| ix.entry(s).frn),
        )
        .collect();
    let pick_live = |rng: &mut Rng| (!live.is_empty()).then(|| live[rng.below(live.len())]);
    match rng.below(100) {
        0..=29 => {
            let parent = dirs[rng.below(dirs.len())];
            ix.insert(raw(*next_frn, parent, rng.pick(&NAMES), false));
            *next_frn += 1;
        }
        30..=49 => {
            let parent = dirs[rng.below(dirs.len())];
            ix.insert(raw(*next_frn, parent, rng.pick(&NAMES), true));
            *next_frn += 1;
        }
        50..=64 => {
            // Any entry: a file, an empty folder or one with entries.
            if let Some(s) = pick_live(rng) {
                let e = ix.entry(s);
                let frn = e.frn;
                if e.flags & flags::DIR != 0 {
                    ghosts.push(frn);
                }
                ix.remove_frn(frn);
            }
        }
        65..=79 => {
            if let Some(s) = pick_live(rng) {
                let e = ix.entry(s);
                let (frn, is_dir) = (e.frn, e.flags & flags::DIR != 0);
                let parent = dirs[rng.below(dirs.len())];
                ix.remove_frn(frn);
                ix.insert(raw(frn, parent, rng.pick(&NAMES), is_dir));
            }
        }
        80..=89 => {
            // Children of a folder that is not there (yet).
            let ghost = 1_000_000 + *next_frn;
            for _ in 0..1 + rng.below(3) {
                ix.insert(raw(*next_frn, ghost, rng.pick(&NAMES), rng.below(2) == 0));
                *next_frn += 1;
            }
            if rng.below(2) == 0 {
                let parent = dirs[rng.below(dirs.len())];
                ix.insert(raw(ghost, parent, rng.pick(&NAMES), true));
            } else {
                ghosts.push(ghost);
            }
        }
        90..=96 => {
            // The missing parent of an existing orphan turns up.
            if !ghosts.is_empty() {
                let missing = ghosts.swap_remove(rng.below(ghosts.len()));
                if ix.find(missing).is_empty() {
                    let parent = dirs[rng.below(dirs.len())];
                    ix.insert(raw(missing, parent, rng.pick(&NAMES), true));
                }
            }
        }
        _ => ix.compact(),
    }
}
