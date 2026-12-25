//! Parallel search over one or more `VolumeIndex`es.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use fixedbitset::FixedBitSet;
use memchr::memmem::{self, Finder};
use rayon::prelude::*;
use regex::Regex;

use crate::index::VolumeIndex;
use crate::model::{Entry, flags};
use crate::query::{Cmp, EntryKind, Node, Query, Term, TimeRange};

/// Slots per work item; `cancel` is checked once per chunk.
const CHUNK: u32 = 64 * 1024;

/// Variant order is part of the IPC wire format (postcard encodes the
/// index); bump `cari_ipc::proto::PROTO_VERSION` if it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    /// Slots at or beyond a set's length count as hidden, so a set computed
    /// before entries were added hides them until it is recomputed.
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
    /// Boxed: a `Finder` is far larger than the other variants.
    Text {
        finder: Box<Finder<'q>>,
        in_path: bool,
    },
    Wild {
        re: &'q Regex,
        in_path: bool,
    },
    Regex {
        re: &'q Regex,
        in_path: bool,
    },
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
                    finder: Box::new(Finder::new(needle.as_bytes())),
                    in_path: *in_path,
                },
                Term::Wild { re, in_path, .. } => Compiled::Wild {
                    re,
                    in_path: *in_path,
                },
                Term::Regex { re, in_path } => Compiled::Regex {
                    re,
                    in_path: *in_path,
                },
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
                let hay = if *in_path {
                    cx.lower_path()
                } else {
                    cx.ix.lower_name(cx.idx)
                };
                finder.find(hay.as_bytes()).is_some()
            }
            Compiled::Wild { re, in_path } | Compiled::Regex { re, in_path } => {
                let hay = if *in_path {
                    cx.path()
                } else {
                    cx.ix.name(cx.idx)
                };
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
                matches!(
                    (k, is_dir),
                    (EntryKind::Folder, true) | (EntryKind::File, false)
                )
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
        Cx {
            ix,
            idx,
            path: OnceCell::new(),
            lower_path: OnceCell::new(),
        }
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

/// The slot of the volume root, which `is_visible` needs to recognise
/// root-level `$` names.
pub(crate) fn root_slot(ix: &VolumeIndex) -> Option<u32> {
    ix.find(ix.info().root_frn).first().copied()
}

/// Whether entry `idx` may be shown: it is searchable, not in `hidden` (nor
/// beyond its length) and,
/// unless `show_system`, neither SYSTEM nor a root-level `$` name.
#[inline]
pub(crate) fn is_visible(
    ix: &VolumeIndex,
    idx: u32,
    root_slot: Option<u32>,
    hidden: Option<&FixedBitSet>,
    show_system: bool,
) -> bool {
    let masked = |b: &FixedBitSet| idx as usize >= b.len() || b.contains(idx as usize);
    if !ix.is_searchable(idx) || hidden.is_some_and(masked) {
        return false;
    }
    if show_system {
        return true;
    }
    let e = ix.entry(idx);
    e.flags & flags::SYSTEM == 0 && !(root_slot == Some(e.parent) && ix.name(idx).starts_with('$'))
}

pub fn search(indexes: &[&VolumeIndex], q: &Query, opts: &SearchOptions) -> SearchResult {
    let Some(root) = &q.root else {
        return SearchResult {
            hits: Vec::new(),
            total: 0,
            cancelled: false,
        };
    };
    let compiled = Compiled::new(root);
    let prefilter = required_needles(root).map(Prefilter::new);
    // Slot of each volume root, to recognise root-level `$` names.
    let roots: Vec<Option<u32>> = indexes.iter().map(|ix| root_slot(ix)).collect();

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
                if !is_visible(ix, idx, root_slot, hidden, opts.show_system) {
                    return;
                }
                if compiled.eval(&Cx::new(ix, idx)) {
                    out.push(Hit { vol: v, idx });
                }
            };
            match &prefilter {
                Some(p) if p.covers(ix, start, end) => p.scan(ix, start, end, &mut visit),
                _ => (start..end).for_each(&mut visit),
            }
            out
        })
        .collect();

    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut hits: Vec<Hit> = chunks.into_iter().flatten().collect();
    top_sorted(&mut hits, indexes, opts);
    SearchResult {
        hits,
        total,
        cancelled: cancelled.load(AtomicOrdering::Relaxed),
    }
}

/// Substrings of which every matching lowercased name contains at least one,
/// searched for in the name arena so that only candidate entries are
/// evaluated. Scanning the arena touches far less memory, and runs far fewer
/// regexes, than testing every entry.
struct Prefilter {
    finders: Vec<Finder<'static>>,
    /// A needle came from a wildcard and contains `s`, which the regex also
    /// matches as U+017F (long s); `to_lowercase` leaves that one unchanged.
    long_s: bool,
}

/// A needle and whether the case-insensitive regex can match it as U+017F.
type Needle<'q> = (Cow<'q, str>, bool);

impl Prefilter {
    fn new(needles: Vec<Needle>) -> Self {
        Prefilter {
            long_s: needles.iter().any(|n| n.1),
            finders: needles
                .iter()
                .map(|n| Finder::new(n.0.as_bytes()).into_owned())
                .collect(),
        }
    }

    /// False if the slots `start..end` may hold matches lacking every needle,
    /// so each must be evaluated.
    fn covers(&self, ix: &VolumeIndex, start: u32, end: u32) -> bool {
        !self.long_s || memmem::find(chunk_arena(ix, start, end), "\u{17f}".as_bytes()).is_none()
    }

    /// Call `visit` once for each candidate slot in `start..end`, in slot order.
    fn scan(&self, ix: &VolumeIndex, start: u32, end: u32, visit: &mut impl FnMut(u32)) {
        if let [finder] = self.finders.as_slice() {
            return scan_arena(ix, finder, start, end, visit);
        }
        let mut slots = Vec::new();
        for finder in &self.finders {
            scan_arena(ix, finder, start, end, &mut |s| slots.push(s));
        }
        slots.sort_unstable();
        slots.dedup();
        slots.into_iter().for_each(visit);
    }
}

/// Needles of which every name matching `node` contains at least one, or `None`
/// if there is no such set. Only terms matched against the name supply them.
fn required_needles(node: &Node) -> Option<Vec<Needle<'_>>> {
    match node {
        Node::Term(term) => {
            let found: Vec<Needle> = match term {
                Term::Text {
                    needle,
                    in_path: false,
                } => vec![(needle.as_str().into(), false)],
                Term::Wild {
                    literal,
                    in_path: false,
                    ..
                } => {
                    vec![(literal.as_str().into(), literal.contains('s'))]
                }
                // The name ends in one of the `.ext`.
                Term::Ext(exts) => exts
                    .iter()
                    .map(|e| (format!(".{e}").into(), false))
                    .collect(),
                _ => return None,
            };
            found.iter().all(|n| !n.0.is_empty()).then_some(found)
        }
        // Each branch must supply needles; a match may satisfy any one.
        Node::Or(v) => {
            let mut all = Vec::new();
            for branch in v {
                all.extend(required_needles(branch)?);
            }
            all.sort_unstable();
            all.dedup();
            Some(all)
        }
        // Any child's set will do: take the one with the longest shortest
        // needle, then the fewest needles.
        Node::And(v) => v.iter().filter_map(required_needles).max_by_key(|set| {
            let shortest = set.iter().map(|n| n.0.len()).min().unwrap_or(0);
            (shortest, Reverse(set.len()))
        }),
        Node::Not(_) => None,
    }
}

/// The part of the lowercased-name arena holding the names of `start..end`.
fn chunk_arena(ix: &VolumeIndex, start: u32, end: u32) -> &[u8] {
    let chunk = &ix.entries()[start as usize..end as usize];
    let (Some(first), Some(last)) = (chunk.first(), chunk.last()) else {
        return &[];
    };
    let arena = ix.lower_arena().as_bytes();
    let hi = (last.lower_off as usize + last.lower_len as usize).min(arena.len());
    &arena[(first.lower_off as usize).min(hi)..hi]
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
    let Some(first) = chunk.first() else {
        return;
    };
    let names = chunk_arena(ix, start, end);
    // Arena offset of `names[0]`; match offsets below are absolute.
    let base = first.lower_off as usize;
    let needle_len = finder.needle().len();
    let name_end = |e: &Entry| e.lower_off as usize + e.lower_len as usize;
    let mut pos = 0;
    while pos < names.len() {
        let Some(rel) = finder.find(&names[pos..]) else {
            return;
        };
        let at = base + pos + rel;
        // First slot whose name ends after the match start.
        let s = chunk.partition_point(|e| name_end(e) <= at);
        let Some(e) = chunk.get(s) else {
            return;
        };
        if e.lower_off as usize <= at && at + needle_len <= name_end(e) {
            visit(start + s as u32);
            pos = name_end(e) - base;
        } else {
            pos = at - base + 1;
        }
    }
}

/// Ordering key of a hit that needs no path.
#[derive(Clone, Copy)]
struct Key<'a> {
    /// Size or modification time, as an order-preserving `u64`; 0 by name.
    primary: u64,
    name: &'a str,
    hit: Hit,
}

/// Above this many items, sorting and path building use all threads.
const PARALLEL: usize = 4096;

/// Keep only the first `limit` hits in sort order, sorted. Full paths are
/// needed only to order hits whose other keys are equal, so they are built once
/// each, and only for equal groups that reach into the first `limit`.
fn top_sorted(hits: &mut Vec<Hit>, indexes: &[&VolumeIndex], opts: &SearchOptions) {
    let limit = opts.limit;
    if limit == 0 {
        hits.clear();
        return;
    }
    let descending = opts.descending;
    if opts.sort == SortKey::Path {
        let all = std::mem::take(hits);
        *hits = first_by_path(&all, |h| *h, indexes, limit, descending);
        return;
    }

    let key = |&hit: &Hit| {
        let ix = indexes[hit.vol as usize];
        let primary = match opts.sort {
            SortKey::Size => ix.entry(hit.idx).size,
            // Flip the sign bit so that negative times sort first.
            SortKey::Modified => (ix.entry(hit.idx).mtime as u64) ^ (1 << 63),
            SortKey::Name | SortKey::Path => 0,
        };
        Key {
            primary,
            name: ix.lower_name(hit.idx),
            hit,
        }
    };
    let order = |a: &Key, b: &Key| {
        let o = a.primary.cmp(&b.primary).then_with(|| a.name.cmp(b.name));
        if descending { o.reverse() } else { o }
    };
    let mut keys: Vec<Key> = hits.par_iter().map(key).collect();
    if keys.len() > limit {
        keys.select_nth_unstable_by(limit - 1, order);
        // Keep everything up to and including the group tied at the cutoff.
        let cutoff = keys[limit - 1];
        keys.retain(|k| order(k, &cutoff).is_le());
    }
    if keys.len() > PARALLEL {
        keys.par_sort_unstable_by(order);
    } else {
        keys.sort_unstable_by(order);
    }

    hits.clear();
    for tied in keys.chunk_by(|a, b| order(a, b).is_eq()) {
        let want = limit - hits.len();
        if want == 0 {
            break;
        }
        match tied {
            [only] => hits.push(only.hit),
            _ => hits.extend(first_by_path(tied, |k| k.hit, indexes, want, descending)),
        }
    }
}

/// The first `limit` of `items` ordered by lowercased full path, then by
/// position (which `descending` does not reverse). Each path is built once.
fn first_by_path<T: Sync>(
    items: &[T],
    hit: impl Fn(&T) -> Hit + Sync,
    indexes: &[&VolumeIndex],
    limit: usize,
    descending: bool,
) -> Vec<Hit> {
    let keyed = |item: &T| {
        let h = hit(item);
        (indexes[h.vol as usize].full_path(h.idx).to_lowercase(), h)
    };
    let order = |a: &(String, Hit), b: &(String, Hit)| {
        let o = a.0.cmp(&b.0);
        let o = if descending { o.reverse() } else { o };
        o.then((a.1.vol, a.1.idx).cmp(&(b.1.vol, b.1.idx)))
    };
    let parallel = items.len() > PARALLEL;
    let mut paths: Vec<(String, Hit)> = if parallel {
        items.par_iter().map(keyed).collect()
    } else {
        items.iter().map(keyed).collect()
    };
    if paths.len() > limit {
        paths.select_nth_unstable_by(limit - 1, order);
        paths.truncate(limit);
    }
    if paths.len() > PARALLEL {
        paths.par_sort_unstable_by(order);
    } else {
        paths.sort_unstable_by(order);
    }
    paths.into_iter().map(|(_, h)| h).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FsKind, RawEntry, VolumeInfo};
    use crate::query::parse;
    use chrono::Local;

    fn vol() -> VolumeInfo {
        VolumeInfo {
            serial: 1,
            root: "C:\\".to_string(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        }
    }

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool, size: u64, attrs: u32) -> RawEntry {
        RawEntry {
            frn,
            parent_frn: parent,
            name: name.to_string(),
            is_dir,
            size,
            mtime: 0,
            ctime: 0,
            attrs,
        }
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

    fn run_with<'a>(
        ix: &VolumeIndex,
        s: &str,
        f: impl FnOnce(&mut SearchOptions<'a>),
    ) -> SearchResult {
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

    #[test]
    fn substring_case_insensitive() {
        assert_eq!(names_of("lnpt"), ["Laporan LNPT.docx"]);
    }
    #[test]
    fn unicode_query() {
        assert_eq!(names_of("école"), ["ÉCOLE 日本 😀.TXT"]);
    }
    #[test]
    fn ext_and_size() {
        assert_eq!(names_of("ext:pdf size:>4mb"), ["besar.pdf"]);
    }
    #[test]
    fn ext_and_size_over_1mb() {
        assert_eq!(names_of("ext:pdf size:>1mb"), ["besar.pdf", "data.pdf"]);
    }
    #[test]
    fn path_term() {
        assert_eq!(names_of(r"siti\ ext:docx"), ["Laporan LNPT.docx"]);
    }
    #[test]
    fn folder_kind() {
        let ix = fixture();
        let r = run_with(&ix, "folder:", |_| {});
        assert!(r.total > 0);
        assert!(
            r.hits
                .iter()
                .all(|h| ix.entry(h.idx).flags & flags::DIR != 0)
        );
    }
    #[test]
    fn limit_and_total() {
        let ix = fixture();
        let r = run_with(&ix, "a", |o| o.limit = 2);
        assert_eq!(r.hits.len(), 2);
        assert!(r.total > 2);
    }
    #[test]
    fn empty_query_no_hits() {
        assert_eq!(run("").total, 0);
    }
    #[test]
    fn orphans_and_deleted_excluded() {
        assert_eq!(run("yatim").total, 0);
    }
    #[test]
    fn deleted_excluded() {
        let mut ix = fixture();
        ix.remove_frn(51);
        assert_eq!(run_with(&ix, "kecil", |_| {}).total, 0);
    }
    #[test]
    fn hidden_bitset_respected() {
        let ix = fixture();
        let mut b = FixedBitSet::with_capacity(ix.slots() as usize);
        b.insert(ix.find(40)[0] as usize);
        let r = run_with(&ix, "lnpt", |o| o.hidden = vec![Some(&b)]);
        assert_eq!(r.total, 0);
        assert_eq!(run_with(&ix, "lnpt", |_| {}).total, 1);
    }
    #[test]
    fn slots_beyond_hidden_bitset_are_hidden() {
        // A mask computed before an insert is shorter than the index: the
        // new slot is hidden until the mask is recomputed (fail closed).
        let mut ix = fixture();
        let b = FixedBitSet::with_capacity(ix.slots() as usize);
        ix.insert(raw(60, 5, "baharu.txt", false, 1, 0));
        assert_eq!(
            run_with(&ix, "baharu", |o| o.hidden = vec![Some(&b)]).total,
            0
        );
        assert_eq!(
            run_with(&ix, "kecil", |o| o.hidden = vec![Some(&b)]).total,
            1
        );
        // No mask for the volume still hides nothing.
        assert_eq!(run_with(&ix, "baharu", |_| {}).total, 1);
        let fresh = FixedBitSet::with_capacity(ix.slots() as usize);
        assert_eq!(
            run_with(&ix, "baharu", |o| o.hidden = vec![Some(&fresh)]).total,
            1
        );
    }
    #[test]
    fn system_hidden_by_default() {
        let ix = fixture();
        assert_eq!(run_with(&ix, "$mft", |_| {}).total, 0);
        assert_eq!(run_with(&ix, "$mft", |o| o.show_system = true).total, 1);
    }
    #[test]
    fn root_level_dollar_name_hidden_without_system_flag() {
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true, 0, 0),
                raw(6, 5, "$Extend", true, 0, 0),
                raw(7, 6, "$deep", false, 0, 0),
            ],
        );
        assert_eq!(run_with(&ix, "$extend", |_| {}).total, 0);
        assert_eq!(run_with(&ix, "$deep", |_| {}).total, 1);
    }
    #[test]
    fn sort_size_desc() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| {
            o.sort = SortKey::Size;
            o.descending = true;
        });
        let sizes: Vec<u64> = r.hits.iter().map(|h| ix.entry(h.idx).size).collect();
        assert_eq!(sizes.len(), 3);
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]));
    }
    #[test]
    fn sort_path_and_default_name_order() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| o.sort = SortKey::Path);
        assert_eq!(names(&ix, &r), ["besar.pdf", "kecil.pdf", "data.pdf"]);
        let r = run_with(&ix, "ext:pdf", |_| {});
        assert_eq!(names(&ix, &r), ["besar.pdf", "data.pdf", "kecil.pdf"]);
    }
    #[test]
    fn limit_keeps_the_top_in_order() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| o.limit = 2);
        assert_eq!(names(&ix, &r), ["besar.pdf", "data.pdf"]);
        assert_eq!(r.total, 3);
    }
    #[test]
    fn equal_names_tie_broken_by_path() {
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true, 0, 0),
                raw(1, 5, "b", true, 0, 0),
                raw(2, 5, "a", true, 0, 0),
                raw(3, 1, "x.txt", false, 0, 0),
                raw(4, 2, "x.txt", false, 0, 0),
            ],
        );
        let r = run_with(&ix, "x.txt", |_| {});
        let paths: Vec<String> = r.hits.iter().map(|h| ix.full_path(h.idx)).collect();
        assert_eq!(paths, [r"C:\a\x.txt", r"C:\b\x.txt"]);
    }
    #[test]
    fn cancel_flag_stops_search() {
        let ix = fixture();
        let flag = AtomicBool::new(true);
        let r = run_with(&ix, "a", |o| o.cancel = Some(&flag));
        assert!(r.cancelled);
        assert_eq!(r.total, 0);
    }
    #[test]
    fn matches_is_public_and_not_filtering_visibility() {
        let ix = fixture();
        let n = q("yatim").root.unwrap();
        assert!(matches(&ix, ix.find(99)[0], &n));
    }
    #[test]
    fn path_term_combined_with_name_term() {
        let ix = fixture();
        let n = q(r"siti\ zzz").root.unwrap();
        assert!(!matches(&ix, ix.find(40)[0], &n));
        let n = q(r"siti\ lnpt").root.unwrap();
        assert!(matches(&ix, ix.find(40)[0], &n));
    }
    #[test]
    fn needle_straddling_two_names_is_not_a_match() {
        // The arena is ba|aab|xa|ay. "aa" straddles "ba|aab" and "xa|ay", and
        // only "aab" contains it.
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true, 0, 0),
                raw(1, 5, "ba", false, 0, 0),
                raw(2, 5, "aab", false, 0, 0),
                raw(3, 5, "xa", false, 0, 0),
                raw(4, 5, "ay", false, 0, 0),
            ],
        );
        let r = run_with(&ix, "aa", |_| {});
        assert_eq!(names(&ix, &r), ["aab"]);
    }
    #[test]
    fn arena_prefilter_agrees_with_brute_force_after_mutation() {
        let mut ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true, 0, 0),
                raw(30, 5, "Users", true, 0, 0),
                raw(31, 30, "Siti", true, 0, 0),
                raw(40, 31, "Laporan LNPT.docx", false, 5000, 0),
                raw(41, 31, "ÉCOLE 日本.txt", false, 5, 0),
                raw(42, 31, "laporan baru.pdf", false, 6, 0),
            ],
        );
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
    /// Every query's hits must equal evaluating `matches` on every entry.
    fn assert_agrees_with_brute_force(ix: &VolumeIndex, queries: &[&str]) {
        for &query in queries {
            let node = q(query).root.unwrap();
            let want: Vec<u32> = ix
                .iter_live()
                .filter(|&i| ix.is_searchable(i) && matches(ix, i, &node))
                .collect();
            let mut got: Vec<u32> = run_with(ix, query, |_| {})
                .hits
                .iter()
                .map(|h| h.idx)
                .collect();
            got.sort();
            assert_eq!(got, want, "query {query:?}");
        }
    }
    #[test]
    fn wildcard_prefilter_agrees_with_brute_force() {
        let names = [
            "Laporan.PDF",
            "a.pdf.bak",
            "lap",
            "xlapx",
            "STRASSE.txt",
            "cla\u{17f}s.txt",
            "\u{212a}elvin.txt",
            "\u{130}stanbul.txt",
            "\u{39f}\u{394}\u{39f}\u{3a3}.doc",
            "caf\u{c9}-menu.js",
            "ab",
            "ba",
            "index.js",
            "pdf",
        ];
        let mut raws = vec![raw(5, 5, ".", true, 0, 0)];
        raws.extend(
            names
                .iter()
                .zip(10..)
                .map(|(n, frn)| raw(frn, 5, n, false, 0, 0)),
        );
        let ix = VolumeIndex::build(vol(), raws);
        assert_agrees_with_brute_force(
            &ix,
            &[
                "*lap*",
                "*.pdf",
                "*.PDF*",
                "l?p",
                "*ss*",
                "*s.txt",
                "s*",
                "k*",
                "*istanbul*",
                "i*",
                "*\u{3bf}\u{3b4}\u{3bf}*",
                "*.doc",
                "caf?-menu*",
                "caf\u{e9}*",
                "*a*b*",
                "*?*",
                "ext:pdf",
                "ext:js",
                "ext:txt laporan",
                "*.js index",
                "*.pdf|*.js",
                "*.pdf|*.zzz",
                "*lap*|*pdf*",
                "lap|index",
                "ab|ba|b",
                "*ss*|*lap*",
                "s*|k*|i*",
                "ext:pdf;js;txt",
                "*.doc|ext:bak",
                "*.pdf|!lap",
                "*.pdf|size:0",
                "*.pdf|caf\u{e9}*",
                "lap *.pdf|*.js",
                "!pdf *.pdf|*lap*",
            ],
        );
        // The long s is a case variant of `s` for the regex.
        assert_eq!(run_with(&ix, "cla*s*", |_| {}).total, 1);
        assert_eq!(run_with(&ix, "*ass.txt", |_| {}).total, 1);
    }
    #[test]
    fn or_branches_all_supply_needles() {
        let needles = |s: &str| {
            let query = q(s);
            required_needles(query.root.as_ref().unwrap())
                .map(|set| set.iter().map(|n| n.0.to_string()).collect::<Vec<_>>())
        };
        let set = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(needles("*.pdf|*.js"), set(&[".js", ".pdf"]));
        assert_eq!(needles("a *.pdf|*.js"), set(&[".js", ".pdf"]));
        assert_eq!(needles("laporan *.pdf|*.js"), set(&["laporan"]));
        assert_eq!(needles("ext:pdf;js|lap"), set(&[".js", ".pdf", "lap"]));
        assert_eq!(needles("*.pdf|size:0"), None);
        assert_eq!(needles("*.pdf|!lap"), None);
        assert_eq!(needles("!lap"), None);
    }
    #[test]
    fn limit_zero_counts_without_hits() {
        let r = run_with(&fixture(), "ext:pdf", |o| o.limit = 0);
        assert!(r.hits.is_empty());
        assert_eq!(r.total, 3);
    }
    #[test]
    fn descending_name() {
        let ix = fixture();
        let r = run_with(&ix, "ext:pdf", |o| o.descending = true);
        assert_eq!(names(&ix, &r), ["kecil.pdf", "data.pdf", "besar.pdf"]);
    }
    #[test]
    fn sort_modified_handles_negative_times() {
        let at = |frn, name, mtime| RawEntry {
            mtime,
            ..raw(frn, 5, name, false, 0, 0)
        };
        let ix = VolumeIndex::build(
            vol(),
            vec![
                raw(5, 5, ".", true, 0, 0),
                at(1, "new", 20),
                at(2, "before-1601", -5),
                at(3, "old", 10),
            ],
        );
        let r = run_with(&ix, "file:", |o| o.sort = SortKey::Modified);
        assert_eq!(names(&ix, &r), ["before-1601", "old", "new"]);
        let r = run_with(&ix, "file:", |o| {
            o.sort = SortKey::Modified;
            o.descending = true;
        });
        assert_eq!(names(&ix, &r), ["new", "old", "before-1601"]);
    }
    /// Large tied groups, cut at every kind of boundary, against a plain sort.
    #[test]
    fn tied_names_across_the_limit_match_a_full_sort() {
        let mut raws = vec![raw(5, 5, ".", true, 0, 0)];
        for d in 0..50u64 {
            raws.push(raw(
                100 + d,
                5,
                &format!("Dir{}", (d * 37) % 50),
                true,
                0,
                0,
            ));
        }
        for i in 0..6000u64 {
            let name = ["index.js", "Index.JS", "a.js", "z.js"]
                [usize::from(i >= 5000) * 2 + (i % 2) as usize];
            raws.push(raw(1000 + i, 100 + i % 50, name, false, i % 3, 0));
        }
        let ix = VolumeIndex::build(vol(), raws);
        for sort in [SortKey::Name, SortKey::Size, SortKey::Path] {
            for descending in [false, true] {
                let mut want: Vec<u32> = run_with(&ix, "ext:js", |_| {})
                    .hits
                    .iter()
                    .map(|h| h.idx)
                    .collect();
                want.sort_by(|&a, &b| {
                    let key = |i: u32| {
                        let size = if sort == SortKey::Size {
                            ix.entry(i).size
                        } else {
                            0
                        };
                        let name = if sort == SortKey::Path {
                            ""
                        } else {
                            ix.lower_name(i)
                        };
                        (size, name, ix.full_path(i).to_lowercase())
                    };
                    let o = key(a).cmp(&key(b));
                    (if descending { o.reverse() } else { o }).then(a.cmp(&b))
                });
                for limit in [1, 499, 500, 1000, 4999, 5000, 5001, usize::MAX] {
                    let r = run_with(&ix, "ext:js", |o| {
                        o.sort = sort;
                        o.descending = descending;
                        o.limit = limit;
                    });
                    let got: Vec<u32> = r.hits.iter().map(|h| h.idx).collect();
                    assert_eq!(
                        got,
                        want[..limit.min(want.len())],
                        "{sort:?} {descending} {limit}"
                    );
                }
            }
        }
    }
    #[test]
    fn not_and_or() {
        assert_eq!(names_of("ext:pdf !kecil !besar"), ["data.pdf"]);
        assert_eq!(names_of("kecil|besar"), ["besar.pdf", "kecil.pdf"]);
    }
}
