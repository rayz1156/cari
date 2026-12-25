//! "Did you mean" suggestions for a query that found nothing.

use fixedbitset::FixedBitSet;
use rayon::prelude::*;

use crate::index::VolumeIndex;
use crate::query::{Node, Query, Term};
use crate::search::{is_visible, root_slot};

/// Largest edit distance a suggestion may have from the term.
const MAX_DIST: usize = 2;

/// Shorter terms (in chars) are within `MAX_DIST` of too many names.
const MIN_TERM: usize = 3;

/// Up to `max` distinct names (original case) whose lowercased stem is within
/// edit distance `MAX_DIST` of `term`, nearest first, then by name. Names that
/// differ only in case are listed once. An extension on `term` is ignored.
///
/// `hidden` is `SearchOptions::hidden`: `hidden[i]` belongs to `indexes[i]`
/// and a missing entry hides nothing. `show_system` is
/// `SearchOptions::show_system`. Otherwise considers the entries `search`
/// shows.
pub fn suggest(
    indexes: &[&VolumeIndex],
    term: &str,
    max: usize,
    hidden: &[Option<&FixedBitSet>],
    show_system: bool,
) -> Vec<String> {
    let term = term.to_lowercase();
    let term: Vec<char> = stem(&term).chars().collect();
    if max == 0 || term.len() < MIN_TERM {
        return Vec::new();
    }

    // (distance, lowercased name, original name), borrowed from the arenas.
    let mut found: Vec<(usize, &str, &str)> = Vec::new();
    for (v, &ix) in indexes.iter().enumerate() {
        let hidden = hidden.get(v).copied().flatten();
        let root = root_slot(ix);
        found.par_extend(
            (0..ix.slots())
                .into_par_iter()
                .with_min_len(4096)
                .map_init(Scratch::default, |scratch, idx| {
                    // Cheap, and tombstones need no distance.
                    if !ix.is_searchable(idx) {
                        return None;
                    }
                    let lower = ix.lower_name(idx);
                    let dist = scratch.distance(&term, stem(lower))?;
                    is_visible(ix, idx, root, hidden, show_system)
                        .then(|| (dist, lower, ix.name(idx)))
                })
                .flatten_iter(),
        );
    }

    found.par_sort_unstable();
    // Equal lowercased names have equal distances, so they are adjacent.
    found.dedup_by(|a, b| a.1 == b.1);
    found
        .into_iter()
        .take(max)
        .map(|f| f.2.to_string())
        .collect()
}

/// The name without its last extension. A leading dot does not start one.
/// The word to base "did you mean" on: the longest plain name term of `q`
/// that is not negated, or `None` if it has none.
pub fn suggestion_term(q: &Query) -> Option<String> {
    fn walk<'a>(n: &'a Node, best: &mut Option<&'a str>) {
        match n {
            Node::And(v) | Node::Or(v) => v.iter().for_each(|c| walk(c, best)),
            Node::Not(_) => {}
            Node::Term(Term::Text {
                needle,
                in_path: false,
            }) => {
                if best.is_none_or(|b| needle.chars().count() > b.chars().count()) {
                    *best = Some(needle);
                }
            }
            Node::Term(_) => {}
        }
    }
    let mut best = None;
    walk(q.root.as_ref()?, &mut best);
    best.map(str::to_string)
}

fn stem(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) if !name.starts_with('.') => stem,
        _ => name,
    }
}

/// Buffers reused from one name to the next.
#[derive(Default)]
struct Scratch {
    chars: Vec<char>,
    /// The last three rows of the distance table.
    rows: [Vec<usize>; 3],
}

impl Scratch {
    /// The optimal string alignment (restricted Damerau-Levenshtein) distance
    /// between `term` and `stem` if it is at most `MAX_DIST`.
    fn distance(&mut self, term: &[char], stem: &str) -> Option<usize> {
        let n = term.len();
        // A char is 1 to 4 bytes: reject by byte length before decoding.
        if stem.len() + MAX_DIST < n || stem.len() > (n + MAX_DIST) * 4 {
            return None;
        }
        self.chars.clear();
        self.chars.extend(stem.chars().take(n + MAX_DIST + 1));
        let s = &self.chars;
        if s.len().abs_diff(n) > MAX_DIST {
            return None;
        }

        let [before, prev, cur] = &mut self.rows;
        before.clear();
        before.resize(n + 1, 0);
        prev.clear();
        prev.extend(0..=n);
        cur.clear();
        cur.resize(n + 1, 0);
        let mut prev_min = 0;
        for i in 1..=s.len() {
            cur[0] = i;
            let mut cur_min = i;
            for j in 1..=n {
                let cost = usize::from(s[i - 1] != term[j - 1]);
                let mut d = (prev[j - 1] + cost).min(prev[j] + 1).min(cur[j - 1] + 1);
                if i > 1 && j > 1 && s[i - 1] == term[j - 2] && s[i - 2] == term[j - 1] {
                    d = d.min(before[j - 2] + 1);
                }
                cur[j] = d;
                cur_min = cur_min.min(d);
            }
            // Later rows build on these two only, and never get smaller.
            if cur_min > MAX_DIST && prev_min > MAX_DIST {
                return None;
            }
            prev_min = cur_min;
            std::mem::swap(before, prev);
            std::mem::swap(prev, cur);
        }
        Some(prev[n]).filter(|&d| d <= MAX_DIST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FsKind, RawEntry, VolumeInfo};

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

    /// An index of `files` directly under the root, with frns from 100.
    fn index(files: &[&str]) -> VolumeIndex {
        let mut raws = vec![raw(5, 5, ".", true)];
        raws.extend(
            files
                .iter()
                .enumerate()
                .map(|(i, n)| raw(100 + i as u64, 5, n, false)),
        );
        volume(raws)
    }

    fn volume(raws: Vec<RawEntry>) -> VolumeIndex {
        let info = VolumeInfo {
            serial: 1,
            root: "C:\\".to_string(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        };
        VolumeIndex::build(info, raws)
    }

    #[test]
    fn finds_near_miss() {
        let ix = index(&["laporan.pdf", "gambar.png"]);
        assert_eq!(suggest(&[&ix], "lapran", 5, &[], false), ["laporan.pdf"]);
        assert_eq!(suggest(&[&ix], "LAPRAN", 5, &[], false), ["laporan.pdf"]);
    }

    #[test]
    fn short_term_and_zero_max_give_nothing() {
        let ix = index(&["ab.txt", "abc.txt"]);
        assert!(suggest(&[&ix], "ab", 5, &[], false).is_empty());
        assert!(suggest(&[&ix], "abc", 0, &[], false).is_empty());
        // Three bytes but one char: still too short.
        assert!(suggest(&[&index(&["报.txt"])], "报", 5, &[], false).is_empty());
    }

    #[test]
    fn distance_limit_is_two() {
        let ix = index(&["laporan.pdf"]);
        assert_eq!(suggest(&[&ix], "lapor", 5, &[], false), ["laporan.pdf"]);
        assert!(suggest(&[&ix], "lapo", 5, &[], false).is_empty());
        assert!(suggest(&[&ix], "laporanxyz", 5, &[], false).is_empty());
        assert!(suggest(&[&ix], "lxpxrxn", 5, &[], false).is_empty());
    }

    #[test]
    fn transposition_counts_once() {
        let ix = index(&["laporan.pdf"]);
        assert_eq!(suggest(&[&ix], "lpaoran", 5, &[], false), ["laporan.pdf"]);
        // Two swaps are distance 2; plain Levenshtein would make this 4.
        assert_eq!(suggest(&[&ix], "lpaoarn", 5, &[], false), ["laporan.pdf"]);
    }

    #[test]
    fn ordered_by_distance_then_name_and_capped() {
        let ix = index(&[
            "kertas2.txt",
            "kerta.txt",
            "Zertas.txt",
            "kertas.txt",
            "Bertas.txt",
        ]);
        let all = [
            "kertas.txt",
            "Bertas.txt",
            "kerta.txt",
            "kertas2.txt",
            "Zertas.txt",
        ];
        assert_eq!(suggest(&[&ix], "kertas", 10, &[], false), all);
        assert_eq!(suggest(&[&ix], "kertas", 2, &[], false), all[..2]);
    }

    #[test]
    fn stem_is_name_without_last_extension() {
        let ix = index(&["arkib.tar.gz", ".gitignore", "tanpaext"]);
        assert_eq!(
            suggest(&[&ix], "arkib.tar.zip", 5, &[], false),
            ["arkib.tar.gz"]
        );
        assert_eq!(suggest(&[&ix], ".gitignor", 5, &[], false), [".gitignore"]);
        assert_eq!(suggest(&[&ix], "tanpaex", 5, &[], false), ["tanpaext"]);
    }

    #[test]
    fn non_ascii_is_compared_by_char() {
        let ix = index(&["Ñandú.txt", "报告书.docx"]);
        assert_eq!(suggest(&[&ix], "nandu", 5, &[], false), ["Ñandú.txt"]);
        assert_eq!(suggest(&[&ix], "ÑANDÚ", 5, &[], false), ["Ñandú.txt"]);
        assert_eq!(suggest(&[&ix], "报告画", 5, &[], false), ["报告书.docx"]);
    }

    #[test]
    fn same_name_is_listed_once() {
        let a = volume(vec![
            raw(5, 5, ".", true),
            raw(30, 5, "A", true),
            raw(31, 5, "B", true),
            raw(40, 30, "laporan.pdf", false),
            raw(41, 31, "laporan.pdf", false),
            raw(42, 30, "lain.pdf", false),
            raw(42, 31, "lain.pdf", false),
        ]);
        let b = index(&["Laporan.pdf"]);
        assert_eq!(suggest(&[&a, &b], "laporn", 5, &[], false), ["Laporan.pdf"]);
        assert_eq!(suggest(&[&a, &b], "lainn", 5, &[], false), ["lain.pdf"]);
    }

    #[test]
    fn deleted_orphan_system_and_root_dollar_entries_are_not_suggested() {
        let mut system = raw(103, 5, "rahsia3.txt", false);
        system.attrs = 0x4;
        let mut ix = volume(vec![
            raw(5, 5, ".", true),
            raw(101, 5, "rahsia1.txt", false),
            raw(102, 999, "rahsia2.txt", false),
            system,
            raw(104, 5, "$rahsia", false),
            raw(105, 5, "rahsia5.txt", false),
            raw(30, 5, "Dalam", true),
            raw(106, 30, "$rahsia9", false),
        ]);
        ix.remove_frn(101);
        // `$` hides a name at the root only.
        assert_eq!(
            suggest(&[&ix], "rahsia", 10, &[], false),
            ["rahsia5.txt", "$rahsia9"]
        );
        // With system entries shown (`--sistem`), as `search` shows them.
        assert_eq!(
            suggest(&[&ix], "rahsia", 10, &[], true),
            ["$rahsia", "rahsia3.txt", "rahsia5.txt", "$rahsia9"]
        );
        assert_eq!(ix.full_path(ix.find(106)[0]), r"C:\Dalam\$rahsia9");
    }

    #[test]
    fn hidden_slots_are_not_suggested() {
        let a = volume(vec![
            raw(5, 5, ".", true),
            raw(30, 5, "Lain", true),
            raw(40, 30, "rahsia1.txt", false),
            raw(41, 5, "rahsia2.txt", false),
        ]);
        let b = index(&["rahsia3.txt"]);
        // As `privacy` will: every slot of the hidden subtree is set.
        let mut bits = FixedBitSet::with_capacity(a.slots() as usize);
        for frn in [30, 40] {
            bits.insert(a.find(frn)[0] as usize);
        }
        // The second volume has no entry, so nothing of it is hidden.
        let hidden = [Some(&bits)];
        assert_eq!(
            suggest(&[&a, &b], "rahsia", 10, &hidden, false),
            ["rahsia2.txt", "rahsia3.txt"]
        );
        let hidden = [None, Some(&bits)];
        assert_eq!(
            suggest(&[&b, &a], "rahsia", 10, &hidden, false),
            ["rahsia2.txt", "rahsia3.txt"]
        );
    }

    #[test]
    fn suggestion_term_is_longest_plain_name_term() {
        let term =
            |s: &str| suggestion_term(&crate::query::parse(s, chrono::Local::now()).unwrap());
        assert_eq!(term("lap laporan ext:pdf").as_deref(), Some("laporan"));
        assert_eq!(term("abc !panjangsekali").as_deref(), Some("abc"));
        assert_eq!(term(r"dokumen\ x").as_deref(), Some("x"));
        assert_eq!(term("ext:pdf"), None);
        assert_eq!(term(""), None);
    }

    #[test]
    fn extension_of_term_is_ignored() {
        let ix = index(&["laporan.pdf", ".gitignore"]);
        assert_eq!(
            suggest(&[&ix], "lapran.pdf", 5, &[], false),
            ["laporan.pdf"]
        );
        assert_eq!(
            suggest(&[&ix], "LAPRAN.DOCX", 5, &[], false),
            ["laporan.pdf"]
        );
        assert_eq!(suggest(&[&ix], ".gitignor", 5, &[], false), [".gitignore"]);
        // Too short once the extension is gone.
        assert!(suggest(&[&index(&["abc.txt"])], "ab.txt", 5, &[], false).is_empty());
    }
}
