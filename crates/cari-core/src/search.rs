//! Parallel search over one or more `VolumeIndex`es.

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use fixedbitset::FixedBitSet;
use memchr::memmem::Finder;
use rayon::prelude::*;
use regex::Regex;

use crate::index::VolumeIndex;
use crate::model::{Entry, flags};
use crate::query::{Cmp, EntryKind, Node, Query, Term, TimeRange};

/// Slots per work item; `cancel` is checked once per chunk.
const CHUNK: u32 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Path,
    Size,
    Modified,
}

pub struct SearchOptions<'a> {
    pub limit: usize,
    pub sort: SortKey,
    pub descending: bool,
    /// Include SYSTEM entries and root-level names starting with `$`.
    pub show_system: bool,
    /// `hidden[i]` belongs to `indexes[i]`; a missing entry hides nothing.
    pub hidden: Vec<Option<&'a FixedBitSet>>,
    pub cancel: Option<&'a AtomicBool>,
}

impl Default for SearchOptions<'_> {
    fn default() -> Self {
        SearchOptions {
            limit: usize::MAX,
            sort: SortKey::Name,
            descending: false,
            show_system: false,
            hidden: Vec::new(),
            cancel: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub vol: u16,
    pub idx: u32,
}

#[derive(Debug)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    /// All matches, not just `hits`.
    pub total: usize,
    pub cancelled: bool,
}

/// A query node prepared for evaluation: needles are compiled once and
/// children are ordered cheapest first so path terms run last.
enum Compiled<'q> {
    And(Vec<Compiled<'q>>),
    Or(Vec<Compiled<'q>>),
    Not(Box<Compiled<'q>>),
    Text { finder: Finder<'q>, in_path: bool },
    Wild { re: &'q Regex, in_path: bool },
    Regex { re: &'q Regex, in_path: bool },
    Ext(&'q [String]),
    Size(Cmp<u64>),
    Modified(TimeRange),
    Created(TimeRange),
    Kind(EntryKind),
}

impl<'q> Compiled<'q> {
    fn new(node: &'q Node) -> Self {
        match node {
            Node::And(v) => Compiled::And(Self::ordered(v)),
            Node::Or(v) => Compiled::Or(Self::ordered(v)),
            Node::Not(n) => Compiled::Not(Box::new(Self::new(n))),
            Node::Term(t) => match t {
                Term::Text { needle, in_path } => Compiled::Text {
                    finder: Finder::new(needle.as_bytes()),
                    in_path: *in_path,
                },
                Term::Wild { re, in_path } => Compiled::Wild { re, in_path: *in_path },
                Term::Regex { re, in_path } => Compiled::Regex { re, in_path: *in_path },
                Term::Ext(e) => Compiled::Ext(e),
                Term::Size(c) => Compiled::Size(*c),
                Term::Modified(r) => Compiled::Modified(*r),
                Term::Created(r) => Compiled::Created(*r),
                Term::Kind(k) => Compiled::Kind(*k),
            },
        }
    }

    fn ordered(nodes: &'q [Node]) -> Vec<Self> {
        let mut v: Vec<Self> = nodes.iter().map(Self::new).collect();
        v.sort_by_key(Self::cost);
        v
    }

    /// Relative evaluation cost; the path is only built at cost 3.
    fn cost(&self) -> u8 {
        match self {
            Compiled::And(v) | Compiled::Or(v) => v.iter().map(Self::cost).max().unwrap_or(0),
            Compiled::Not(n) => n.cost(),
            Compiled::Text { in_path: true, .. }
            | Compiled::Wild { in_path: true, .. }
            | Compiled::Regex { in_path: true, .. } => 3,
            Compiled::Wild { .. } | Compiled::Regex { .. } => 2,
            Compiled::Text { .. } | Compiled::Ext(_) => 1,
            _ => 0,
        }
    }

    fn eval(&self, cx: &Cx) -> bool {
        match self {
            Compiled::And(v) => v.iter().all(|c| c.eval(cx)),
            Compiled::Or(v) => v.iter().any(|c| c.eval(cx)),
            Compiled::Not(n) => !n.eval(cx),
            Compiled::Text { finder, in_path } => {
                let hay = if *in_path { cx.lower_path() } else { cx.ix.lower_name(cx.idx) };
                finder.find(hay.as_bytes()).is_some()
            }
            Compiled::Wild { re, in_path } | Compiled::Regex { re, in_path } => {
                let hay = if *in_path { cx.path() } else { cx.ix.name(cx.idx) };
                re.is_match(hay)
            }
            Compiled::Ext(exts) => cx
                .ix
                .lower_name(cx.idx)
                .rsplit_once('.')
                .is_some_and(|(_, e)| exts.iter().any(|x| x == e)),
            Compiled::Size(c) => cmp_ok(c, cx.ix.entry(cx.idx).size),
            Compiled::Modified(r) => in_range(r, cx.ix.entry(cx.idx).mtime),
            Compiled::Created(r) => in_range(r, cx.ix.entry(cx.idx).ctime),
            Compiled::Kind(k) => {
                let is_dir = cx.ix.entry(cx.idx).flags & flags::DIR != 0;
                matches!((k, is_dir), (EntryKind::Folder, true) | (EntryKind::File, false))
            }
        }
    }
}

fn cmp_ok(c: &Cmp<u64>, v: u64) -> bool {
    match *c {
        Cmp::Lt(x) => v < x,
        Cmp::Le(x) => v <= x,
        Cmp::Gt(x) => v > x,
        Cmp::Ge(x) => v >= x,
        Cmp::Eq(x) => v == x,
        Cmp::Between(a, b) => v >= a && v <= b,
    }
}

fn in_range(r: &TimeRange, t: i64) -> bool {
    t >= r.start && t < r.end
}

/// Per-entry evaluation context; the path is built on first use only.
struct Cx<'a> {
    ix: &'a VolumeIndex,
    idx: u32,
    path: OnceCell<String>,
    lower_path: OnceCell<String>,
}

impl<'a> Cx<'a> {
    fn new(ix: &'a VolumeIndex, idx: u32) -> Self {
        Cx { ix, idx, path: OnceCell::new(), lower_path: OnceCell::new() }
    }

    fn path(&self) -> &str {
        self.path.get_or_init(|| self.ix.full_path(self.idx))
    }

    fn lower_path(&self) -> &str {
        self.lower_path.get_or_init(|| self.path().to_lowercase())
    }
}

/// Whether entry `idx` satisfies `node`. Does not apply visibility rules
/// (deleted, orphan, hidden, system); `search` does.
pub fn matches(ix: &VolumeIndex, idx: u32, node: &Node) -> bool {
    Compiled::new(node).eval(&Cx::new(ix, idx))
}

pub fn search(indexes: &[&VolumeIndex], q: &Query, opts: &SearchOptions) -> SearchResult {
    let Some(root) = &q.root else {
        return SearchResult { hits: Vec::new(), total: 0, cancelled: false };
    };
    let compiled = Compiled::new(root);
    let prefilter = prefilter_needle(root).map(|n| Finder::new(n.as_bytes()));
    // Slot of each volume root, to recognise root-level `$` names.
    let roots: Vec<Option<u32>> = indexes
        .iter()
        .map(|ix| ix.find(ix.info().root_frn).first().copied())
        .collect();

    let mut work: Vec<(u16, u32)> = Vec::new();
    for (v, ix) in indexes.iter().enumerate() {
        let mut start = 0u32;
        while start < ix.slots() {
            work.push((v as u16, start));
            start = start.saturating_add(CHUNK);
        }
    }

    let cancelled = AtomicBool::new(false);
    let chunks: Vec<Vec<Hit>> = work
        .par_iter()
        .map(|&(v, start)| {
            let stop = opts.cancel.is_some_and(|c| c.load(AtomicOrdering::Relaxed));
            if stop || cancelled.load(AtomicOrdering::Relaxed) {
                cancelled.store(true, AtomicOrdering::Relaxed);
                return Vec::new();
            }
            let ix = indexes[v as usize];
            let hidden = opts.hidden.get(v as usize).copied().flatten();
            let root_slot = roots[v as usize];
            let end = start.saturating_add(CHUNK).min(ix.slots());
            let mut out = Vec::new();
            let mut visit = |idx: u32| {
                if !ix.is_searchable(idx) {
                    return;
                }
                if hidden.is_some_and(|b| b.contains(idx as usize)) {
                    return;
                }
                if !opts.show_system {
                    let e = ix.entry(idx);
                    if e.flags & flags::SYSTEM != 0
                        || (root_slot == Some(e.parent) && ix.name(idx).starts_with('$'))
                    {
                        return;
                    }
                }
                if compiled.eval(&Cx::new(ix, idx)) {
                    out.push(Hit { vol: v, idx });
                }
            };
            match &prefilter {
                Some(finder) => scan_arena(ix, finder, start, end, &mut visit),
                None => (start..end).for_each(&mut visit),
            }
            out
        })
        .collect();

    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut hits: Vec<Hit> = chunks.into_iter().flatten().collect();
    top_sorted(&mut hits, indexes, opts);
    SearchResult { hits, total, cancelled: cancelled.load(AtomicOrdering::Relaxed) }
}

/// A name needle every match must contain: the root itself, or the longest
/// such needle among the children of a top-level AND. Scanning the name arena
/// for it touches far less memory than testing every entry.
fn prefilter_needle(root: &Node) -> Option<&str> {
    fn text(n: &Node) -> Option<&str> {
        match n {
            Node::Term(Term::Text { needle, in_path: false }) if !needle.is_empty() => {
                Some(needle.as_str())
            }
            _ => None,
        }
    }
    match root {
        Node::And(v) => v.iter().filter_map(text).max_by_key(|n| n.len()),
        n => text(n),
    }
}

/// Call `visit` for each slot in `start..end` whose lowercased name contains
/// the needle, in slot order. Matches that straddle two names are skipped.
fn scan_arena(
    ix: &VolumeIndex,
    finder: &Finder,
    start: u32,
    end: u32,
    visit: &mut impl FnMut(u32),
) {
    let chunk = &ix.entries()[start as usize..end as usize];
    let (Some(first), Some(last)) = (chunk.first(), chunk.last()) else {
        return;
    };
    let arena = ix.lower_arena().as_bytes();
    let hi = (last.lower_off as usize + last.lower_len as usize).min(arena.len());
    let needle_len = finder.needle().len();
    let name_end = |e: &Entry| e.lower_off as usize + e.lower_len as usize;
    let mut pos = first.lower_off as usize;
    while pos < hi {
        let Some(rel) = finder.find(&arena[pos..hi]) else {
            return;
        };
        let at = pos + rel;
        // First slot whose name ends after the match start.
        let s = chunk.partition_point(|e| name_end(e) <= at);
        let Some(e) = chunk.get(s) else {
            return;
        };
        if e.lower_off as usize <= at && at + needle_len <= name_end(e) {
            visit(start + s as u32);
            pos = name_end(e);
        } else {
            pos = at + 1;
        }
    }
}

/// Keep only the first `limit` hits in sort order, sorted.
fn top_sorted(hits: &mut Vec<Hit>, indexes: &[&VolumeIndex], opts: &SearchOptions) {
    let limit = opts.limit;
    if limit == 0 {
        hits.clear();
        return;
    }
    let dir = |o: Ordering| if opts.descending { o.reverse() } else { o };
    if opts.sort == SortKey::Path {
        // Paths are costly; build each once.
        let mut keyed: Vec<(String, Hit)> = hits
            .drain(..)
            .map(|h| (indexes[h.vol as usize].full_path(h.idx).to_lowercase(), h))
            .collect();
        let cmp = |a: &(String, Hit), b: &(String, Hit)| {
            dir(a.0.cmp(&b.0)).then((a.1.vol, a.1.idx).cmp(&(b.1.vol, b.1.idx)))
        };
        if keyed.len() > limit {
            keyed.select_nth_unstable_by(limit - 1, cmp);
            keyed.truncate(limit);
        }
        keyed.sort_unstable_by(cmp);
        hits.extend(keyed.into_iter().map(|(_, h)| h));
        return;
    }
    let cmp = |a: &Hit, b: &Hit| {
        let (ia, ib) = (indexes[a.vol as usize], indexes[b.vol as usize]);
        let (ea, eb) = (ia.entry(a.idx), ib.entry(b.idx));
        let primary = match opts.sort {
            SortKey::Size => ea.size.cmp(&eb.size),
            SortKey::Modified => ea.mtime.cmp(&eb.mtime),
            _ => Ordering::Equal,
        };
        let by_name = ia.lower_name(a.idx).cmp(ib.lower_name(b.idx));
        dir(primary.then(by_name)).then_with(|| {
            // Equal names: break the tie by path, then by position.
            dir(ia.full_path(a.idx).to_lowercase().cmp(&ib.full_path(b.idx).to_lowercase()))
                .then((a.vol, a.idx).cmp(&(b.vol, b.idx)))
        })
    };
    if hits.len() > limit {
        hits.select_nth_unstable_by(limit - 1, cmp);
        hits.truncate(limit);
    }
    hits.sort_unstable_by(cmp);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FsKind, RawEntry, VolumeInfo};
    use crate::query::parse;
    use chrono::Local;

    fn vol() -> VolumeInfo {
        VolumeInfo { serial: 1, root: "C:\\".to_string(), fs: FsKind::Ntfs, root_frn: 5 }
    }

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool, size: u64, attrs: u32) -> RawEntry {
        RawEntry { frn, parent_frn: parent, name: name.to_string(), is_dir, size, mtime: 0, ctime: 0, attrs }
    }

    fn fixture() -> VolumeIndex {
        VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true, 0, 0),
                raw(6, 5, "$MFT", false, 4096, 4),
                raw(30, 5, "Users", true, 0, 0),
                raw(31, 30, "Siti", true, 0, 0),
                raw(40, 31, "Laporan LNPT.docx", false, 5000, 0),
                raw(41, 30, "Ali", true, 0, 0),
                raw(42, 41, "Gambar.png", false, 300, 0),
                raw(9, 5, "ÉCOLE 日本 😀.TXT", false, 10, 0),
                raw(50, 5, "besar.pdf", false, 5 * 1024 * 1024, 0),
                raw(51, 5, "kecil.pdf", false, 1000, 0),
                raw(52, 30, "data.pdf", false, 2 * 1024 * 1024 + 7, 0),
                raw(99, 777, "yatim.txt", false, 1, 0),
            ],
        )
    }

    fn q(s: &str) -> Query {
        parse(s, Local::now()).expect("query parses")
    }

    fn run_with<'a>(ix: &VolumeIndex, s: &str, f: impl FnOnce(&mut SearchOptions<'a>)) -> SearchResult {
        let mut o = SearchOptions::default();
        f(&mut o);
        search(&[ix], &q(s), &o)
    }

    fn run(s: &str) -> SearchResult {
        run_with(&fixture(), s, |_| {})
    }

    fn names(ix: &VolumeIndex, r: &SearchResult) -> Vec<String> {
        r.hits.iter().map(|h| ix.name(h.idx).to_string()).collect()
    }

    fn names_of(s: &str) -> Vec<String> {
        let ix = fixture();
        names(&ix, &run_with(&ix, s, |_| {}))
    }

    #[test] fn substring_case_insensitive() { assert_eq!(names_of("lnpt"), ["Laporan LNPT.docx"]); }
    #[test] fn unicode_query() { assert_eq!(names_of("école"), ["ÉCOLE 日本 😀.TXT"]); }
    #[test] fn ext_and_size() { assert_eq!(names_of("ext:pdf size:>4mb"), ["besar.pdf"]); }
    #[test] fn ext_and_size_over_1mb() { assert_eq!(names_of("ext:pdf size:>1mb"), ["besar.pdf", "data.pdf"]); }
    #[test] fn path_term() { assert_eq!(names_of(r"siti\ ext:docx"), ["Laporan LNPT.docx"]); }
    #[test] fn folder_kind() {
        let ix = fixture();
        let r = run_with(&ix, "folder:", |_| {});
        assert!(r.total > 0);
        assert!(r.hits.iter().all(|h| ix.entry(h.idx).flags & flags::DIR != 0));
    }
    #[test] fn limit_and_total() {
        let ix = fixture();
        let r = run_with(&ix, "a", |o| o.limit = 2);
        assert_eq!(r.hits.len(), 2);
        assert!(r.total > 2);
    }
    #[test] fn empty_query_no_hits() { assert_eq!(run("").total, 0); }
    #[test] fn orphans_and_deleted_excluded() { assert_eq!(run("yatim").total, 0); }
    #[test] fn deleted_excluded() {
        let mut ix = fixture();
        ix.remove_frn(51);
        assert_eq!(run_with(&ix, "kecil", |_| {}).total, 0);
    }
    #[test] fn hidden_bitset_respected() {
        let ix = fixture();
        let mut b = FixedBitSet::with_capacity(ix.slots() as usize);
        b.insert(ix.find(40)[0] as usize);
        let r = run_with(&ix, "lnpt", |o| o.hidden = vec![Some(&b)]);
        assert_eq!(r.total, 0);
        assert_eq!(run_with(&ix, "lnpt", |_| {}).total, 1);
    }
    #[test] fn system_hidden_by_default() {
        let ix = fixture();
        assert_eq!(run_with(&ix, "$mft", |_| {}).total, 0);
        assert_eq!(run_with(&ix, "$mft", |o| o.show_system = true).total, 1);
    }
    #[test] fn root_level_dollar_name_hidden_without_system_flag() {
        let ix = VolumeIndex::build(vol(), vec![
            raw(5, 5, ".", true, 0, 0),
            raw(6, 5, "$Extend", true, 0, 0),
            raw(7, 6, "$deep", false, 0, 0),
        ]);
        assert_eq!(run_with(&ix, "$extend", |_| {}).total, 0);
        assert_eq!(run_with(&ix, "$deep", |_| {}).total, 1);
    }
    #[test] fn sort_size_desc() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| { o.sort = SortKey::Size; o.descending = true; });
        let sizes: Vec<u64> = r.hits.iter().map(|h| ix.entry(h.idx).size).collect();
        assert_eq!(sizes.len(), 3);
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]));
    }
    #[test] fn sort_path_and_default_name_order() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| o.sort = SortKey::Path);
        assert_eq!(names(&ix, &r), ["besar.pdf", "kecil.pdf", "data.pdf"]);
        let r = run_with(&ix, "ext:pdf", |_| {});
        assert_eq!(names(&ix, &r), ["besar.pdf", "data.pdf", "kecil.pdf"]);
    }
    #[test] fn limit_keeps_the_top_in_order() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| o.limit = 2);
        assert_eq!(names(&ix, &r), ["besar.pdf", "data.pdf"]);
        assert_eq!(r.total, 3);
    }
    #[test] fn equal_names_tie_broken_by_path() {
        let ix = VolumeIndex::build(vol(), vec![
            raw(5, 5, ".", true, 0, 0),
            raw(1, 5, "b", true, 0, 0),
            raw(2, 5, "a", true, 0, 0),
            raw(3, 1, "x.txt", false, 0, 0),
            raw(4, 2, "x.txt", false, 0, 0),
        ]);
        let r = run_with(&ix, "x.txt", |_| {});
        let paths: Vec<String> = r.hits.iter().map(|h| ix.full_path(h.idx)).collect();
        assert_eq!(paths, [r"C:\a\x.txt", r"C:\b\x.txt"]);
    }
    #[test] fn cancel_flag_stops_search() {
        let ix = fixture();
        let flag = AtomicBool::new(true);
        let r = run_with(&ix, "a", |o| o.cancel = Some(&flag));
        assert!(r.cancelled);
        assert_eq!(r.total, 0);
    }
    #[test] fn matches_is_public_and_not_filtering_visibility() {
        let ix = fixture();
        let n = q("yatim").root.unwrap();
        assert!(matches(&ix, ix.find(99)[0], &n));
    }
    #[test] fn path_term_combined_with_name_term() {
        let ix = fixture();
        let n = q(r"siti\ zzz").root.unwrap();
        assert!(!matches(&ix, ix.find(40)[0], &n));
        let n = q(r"siti\ lnpt").root.unwrap();
        assert!(matches(&ix, ix.find(40)[0], &n));
    }
    #[test] fn needle_straddling_two_names_is_not_a_match() {
        // Arena is "baaab" + "aa" + "xa"+"ay": "aa" straddles "ba|aab" and "aa|xa" only
        // when the neighbours are not matches themselves.
        let ix = VolumeIndex::build(vol(), vec![
            raw(5, 5, ".", true, 0, 0),
            raw(1, 5, "ba", false, 0, 0),
            raw(2, 5, "aab", false, 0, 0),
            raw(3, 5, "xa", false, 0, 0),
            raw(4, 5, "ay", false, 0, 0),
        ]);
        let r = run_with(&ix, "aa", |_| {});
        assert_eq!(names(&ix, &r), ["aab"]);
    }
    #[test] fn arena_prefilter_agrees_with_brute_force_after_mutation() {
        let mut ix = VolumeIndex::build(vol(), vec![
            raw(5, 5, ".", true, 0, 0),
            raw(30, 5, "Users", true, 0, 0),
            raw(31, 30, "Siti", true, 0, 0),
            raw(40, 31, "Laporan LNPT.docx", false, 5000, 0),
            raw(41, 31, "ÉCOLE 日本.txt", false, 5, 0),
            raw(42, 31, "laporan baru.pdf", false, 6, 0),
        ]);
        ix.insert(raw(43, 30, "lapor lap.txt", false, 7, 0));
        ix.remove_frn(42);
        for round in 0..2 {
            for needle in ["lap", "l", "o", "école", "txt", "x.t", "zzz", "日本"] {
                let r = run_with(&ix, needle, |_| {});
                let node = q(needle).root.unwrap();
                let mut want: Vec<u32> = ix
                    .iter_live()
                    .filter(|&i| ix.is_searchable(i) && matches(&ix, i, &node))
                    .collect();
                let mut got: Vec<u32> = r.hits.iter().map(|h| h.idx).collect();
                want.sort();
                got.sort();
                assert_eq!(got, want, "needle {needle:?}, round {round}");
            }
            ix.compact();
        }
    }
    #[test] fn not_and_or() {
        assert_eq!(names_of("ext:pdf !kecil !besar"), ["data.pdf"]);
        assert_eq!(names_of("kecil|besar"), ["besar.pdf", "kecil.pdf"]);
    }
}
