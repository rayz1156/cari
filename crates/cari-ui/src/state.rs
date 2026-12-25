//! The search window's state, kept free of egui and Win32 so it can be
//! unit-tested: the query and its debounce, the result rows and their
//! paging, the selection, the sort and the keyboard.
//!
//! The view feeds it input (`set_query`, `tick`, `click`, `on_key`,
//! `sort_by`, `need_rows`) and backend answers (`on_results`); the
//! methods hand back the [`Command`]s the backend or the shell must carry
//! out.
//!
//! # Searches and pages
//!
//! Every search gets a new `seq`. Answers for any other `seq` are dropped,
//! so a slow answer to an old query never overwrites a newer one. The rows
//! on screen stay until the first page of the new search arrives, which
//! avoids a blank list on every keystroke; they are then replaced, so only
//! one result set is ever held.
//!
//! Later pages are asked for at the previous page's `next_offset`, never at
//! `offset + rows.len()`: the indexer skips positions this user may not see
//! and may cut a page short at its byte budget.
//!
//! # Silent restart
//!
//! An `Error` with an empty message is not for display: the indexer has
//! dropped this search's kept results (a newer search on the connection, a
//! volume rescan or a drive plugged in or out). The search is sent again
//! under a new `seq`. The rows on screen stay until the new first page
//! replaces them, and the rows that were selected are selected again by
//! path, so the restart is not seen. A restart never mixes rows of two
//! attempts, so no row can appear twice.

use std::collections::BTreeSet;
use std::ops::Range;
use std::time::{Duration, Instant};

use cari_core::i18n::{Lang, Msg, t};
use cari_core::search::SortKey;
use cari_ipc::proto::{HitRow, Response, SearchReq};

/// Rows asked for per search and per page.
pub const PAGE: u32 = 1000;
/// Quiet time after the last keystroke before the search is sent.
pub const DEBOUNCE: Duration = Duration::from_millis(60);
/// A page is asked for when the view comes this close to the last loaded
/// row.
const PREFETCH: usize = 200;
/// Silent restarts in a row, with no results in between, before giving up
/// (the indexer keeps dropping the search; the next search tries again).
const MAX_RESTARTS: u32 = 20;
/// Rows moved by PageUp/PageDown until the view says how many fit.
const DEFAULT_PAGE_ROWS: usize = 20;

/// A notice shown above the results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Banner {
    /// No elevated indexer: this process searches its own copy.
    SlowMode,
    /// The connection to the indexer was lost.
    IndexerLost,
    /// These volumes' indexes may be missing recent changes.
    Stale(Vec<String>),
}

/// Work the state hands to the backend or the shell.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Search(SearchReq),
    Page {
        seq: u64,
        offset: u32,
        count: u32,
    },
    Open(Vec<String>),
    /// Show the folder holding this path, with it selected.
    OpenFolder(String),
    /// Put the files on the clipboard.
    CopyFiles(Vec<String>),
    /// Put the paths on the clipboard as text (joined by the caller).
    CopyPaths(Vec<String>),
    Recycle(Vec<String>),
    /// Hide the window.
    Hide,
    ContextMenu(Vec<String>),
}

/// Keys the results list reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Enter,
    CtrlEnter,
    CtrlC,
    CtrlShiftC,
    Delete,
    Esc,
    Up,
    Down,
    ShiftUp,
    ShiftDown,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlA,
}

pub struct UiState {
    pub query: String,
    /// Loaded rows of the results on screen.
    pub rows: Vec<HitRow>,
    /// Hits of the results on screen; more than `rows.len()` until every
    /// page is loaded (and possibly after, for hits this user may not see).
    pub total: u64,
    /// Indexes into `rows`.
    pub selected: BTreeSet<usize>,
    /// Where a Shift selection starts.
    pub anchor: Option<usize>,
    pub sort: SortKey,
    pub descending: bool,
    /// `seq` of the newest search sent (0 before the first).
    pub seq: u64,
    pub status_line: String,
    pub banner: Option<Banner>,
    /// "Did you mean" terms when the results are empty.
    pub suggestions: Vec<String>,
    pub lang: Lang,
    /// "Papar semua fail": no privacy filtering.
    pub show_all: bool,
    pub show_system: bool,
    /// Rows that fit in the view, for PageUp/PageDown.
    pub page_rows: usize,
    /// The row keyboard moves start from; the view keeps it in sight.
    cursor: Option<usize>,
    /// When the pending query is due to be searched.
    due: Option<Instant>,
    /// Query, sort and options of search `seq`.
    sent: Option<Sent>,
    /// `seq` of the search the rows on screen belong to.
    rows_seq: u64,
    /// Where the next page of `rows_seq` starts.
    next_offset: u32,
    /// A page has been asked for and not answered.
    page_pending: bool,
    /// No more pages will come for `rows_seq`.
    exhausted: bool,
    /// Paths to select again when a restarted search's first page arrives.
    reselect: Option<Vec<String>>,
    /// Silent restarts since the last results.
    restarts: u32,
}

/// What a search was sent with.
#[derive(Debug, Clone, PartialEq)]
struct Sent {
    query: String,
    sort: SortKey,
    descending: bool,
    show_all: bool,
    show_system: bool,
}

impl UiState {
    pub fn new(lang: Lang) -> Self {
        Self {
            query: String::new(),
            rows: Vec::new(),
            total: 0,
            selected: BTreeSet::new(),
            anchor: None,
            sort: SortKey::Name,
            descending: false,
            seq: 0,
            status_line: String::new(),
            banner: None,
            suggestions: Vec::new(),
            lang,
            show_all: false,
            show_system: false,
            page_rows: DEFAULT_PAGE_ROWS,
            cursor: None,
            due: None,
            sent: None,
            rows_seq: 0,
            next_offset: 0,
            page_pending: false,
            exhausted: true,
            reselect: None,
            restarts: 0,
        }
    }

    /// The query text changed. Returns `None`: the search goes out from
    /// [`UiState::tick`] once [`DEBOUNCE`] has passed with no further
    /// change.
    #[must_use]
    pub fn set_query(&mut self, q: String, now: Instant) -> Option<Command> {
        self.query = q;
        self.due = Some(now + DEBOUNCE);
        None
    }

    /// Sends the debounced search once it is due. Call every frame while
    /// [`UiState::search_due`] is `Some`. A query that ends up as it was
    /// last searched (typed and erased within the debounce) is not sent
    /// again.
    #[must_use]
    pub fn tick(&mut self, now: Instant) -> Option<Command> {
        let due = self.due?;
        if now < due {
            return None;
        }
        self.due = None;
        if self.sent.as_ref() == Some(&self.wanted()) {
            return None;
        }
        Some(self.search_now())
    }

    /// When the pending search is due, for scheduling a repaint.
    pub fn search_due(&self) -> Option<Instant> {
        self.due
    }

    /// Searches the current query now with the current options (first
    /// search, or after `show_all`/`show_system` changed). Any pending
    /// debounced search is folded into this one.
    pub fn search_now(&mut self) -> Command {
        self.due = None;
        self.restarts = 0;
        self.reselect = None;
        let sent = self.wanted();
        self.send(sent)
    }

    /// An answer from the backend. Answers to any search but the newest
    /// are dropped. Returns the search to send again when the indexer has
    /// dropped this one (an `Error` with an empty message).
    #[must_use]
    pub fn on_results(&mut self, r: Response) -> Option<Command> {
        match r {
            Response::Results {
                seq,
                offset,
                next_offset,
                total,
                rows,
                suggestions,
                elapsed_ms,
                indexed,
                stale,
            } => {
                if seq != self.seq || seq == 0 {
                    return None;
                }
                if offset == 0 && self.rows_seq != seq {
                    self.replace_rows(rows);
                    self.suggestions = suggestions;
                    self.restarts = 0;
                } else if self.rows_seq == seq && self.page_pending && offset == self.next_offset {
                    self.rows.extend(rows);
                    self.page_pending = false;
                } else {
                    // A repeat, or a page of a first page that never came.
                    return None;
                }
                // A page that covered no position means there are no more.
                self.exhausted = u64::from(next_offset) >= total || next_offset <= offset;
                self.next_offset = next_offset;
                self.total = total;
                self.status_line = self.status(indexed, elapsed_ms, stale);
                None
            }
            Response::Error { seq, message } => {
                if seq != self.seq || seq == 0 {
                    return None;
                }
                if message.is_empty() {
                    return self.restart();
                }
                self.status_line = message;
                if self.rows_seq == seq {
                    // A later page failed: keep what was loaded.
                    self.page_pending = false;
                    self.exhausted = true;
                } else {
                    self.replace_rows(Vec::new());
                    self.suggestions.clear();
                    self.total = 0;
                }
                None
            }
            Response::Status { volumes } => {
                if matches!(self.banner, None | Some(Banner::Stale(_))) {
                    let stale: Vec<String> = volumes
                        .into_iter()
                        .filter(|v| v.stale)
                        .map(|v| v.root)
                        .collect();
                    self.banner = (!stale.is_empty()).then_some(Banner::Stale(stale));
                }
                None
            }
            Response::Hello { .. } | Response::Ok => None,
        }
    }

    /// The view shows rows `visible`. Returns the next page when they come
    /// within [`PREFETCH`] rows of the last loaded row, once per page.
    #[must_use]
    pub fn need_rows(&mut self, visible: Range<usize>) -> Option<Command> {
        if self.rows_seq != self.seq
            || self.page_pending
            || self.exhausted
            || visible.end + PREFETCH < self.rows.len()
        {
            return None;
        }
        self.page_pending = true;
        Some(Command::Page {
            seq: self.seq,
            offset: self.next_offset,
            count: PAGE,
        })
    }

    #[must_use]
    pub fn on_key(&mut self, k: Key) -> Option<Command> {
        let selected = || Some(self.selected_paths()).filter(|p| !p.is_empty());
        match k {
            Key::Enter => selected().map(Command::Open),
            Key::CtrlEnter => selected()
                .and_then(|p| p.into_iter().next())
                .map(Command::OpenFolder),
            Key::CtrlC => selected().map(Command::CopyFiles),
            Key::CtrlShiftC => selected().map(Command::CopyPaths),
            Key::Delete => selected().map(Command::Recycle),
            Key::Esc => Some(Command::Hide),
            Key::CtrlA => {
                self.selected = (0..self.rows.len()).collect();
                None
            }
            Key::Up => self.move_cursor(-1, false),
            Key::Down => self.move_cursor(1, false),
            Key::ShiftUp => self.move_cursor(-1, true),
            Key::ShiftDown => self.move_cursor(1, true),
            Key::PageUp => self.move_cursor(-(self.page_rows.max(1) as isize), false),
            Key::PageDown => self.move_cursor(self.page_rows.max(1) as isize, false),
            Key::Home => self.move_cursor(isize::MIN, false),
            Key::End => self.move_cursor(isize::MAX, false),
        }
    }

    /// A click on `row`: plain selects only it, Ctrl toggles it, Shift
    /// selects from the anchor to it (Ctrl+Shift adds that range).
    pub fn click(&mut self, row: usize, ctrl: bool, shift: bool) {
        if row >= self.rows.len() {
            return;
        }
        self.cursor = Some(row);
        match (ctrl, shift) {
            (false, false) => {
                self.selected = BTreeSet::from([row]);
                self.anchor = Some(row);
            }
            (true, false) => {
                if !self.selected.remove(&row) {
                    self.selected.insert(row);
                }
                self.anchor = Some(row);
            }
            (_, true) => {
                let anchor = *self.anchor.get_or_insert(row);
                if !ctrl {
                    self.selected.clear();
                }
                self.selected.extend(anchor.min(row)..=anchor.max(row));
            }
        }
    }

    /// A right click on `row`: selects it unless it is already selected,
    /// then asks for the context menu of the selection.
    #[must_use]
    pub fn context_menu(&mut self, row: usize) -> Option<Command> {
        if row >= self.rows.len() {
            return None;
        }
        if !self.selected.contains(&row) {
            self.click(row, false, false);
        }
        Some(Command::ContextMenu(self.selected_paths()))
    }

    /// Sorts by `k`; the same key again flips the direction. Searches
    /// again at once.
    pub fn sort_by(&mut self, k: SortKey) -> Command {
        if self.sort == k {
            self.descending = !self.descending;
        } else {
            self.sort = k;
            self.descending = false;
        }
        self.search_now()
    }

    /// The row keyboard moves start from, for scrolling it into view.
    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    /// Paths of the selected rows, in row order.
    pub fn selected_paths(&self) -> Vec<String> {
        self.selected
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .map(|r| r.path.clone())
            .collect()
    }

    /// What a search sent now would carry.
    fn wanted(&self) -> Sent {
        Sent {
            query: self.query.clone(),
            sort: self.sort,
            descending: self.descending,
            show_all: self.show_all,
            show_system: self.show_system,
        }
    }

    /// Sends `sent` under a new `seq`. The rows on screen stay until its
    /// first page arrives.
    fn send(&mut self, sent: Sent) -> Command {
        self.seq += 1;
        self.page_pending = false;
        let req = SearchReq {
            seq: self.seq,
            query: sent.query.clone(),
            page: PAGE,
            sort: sent.sort,
            descending: sent.descending,
            show_all: sent.show_all,
            show_system: sent.show_system,
            lang: self.lang,
        };
        self.sent = Some(sent);
        Command::Search(req)
    }

    /// The indexer dropped search `seq`: sends exactly what was searched
    /// again, even if the box has changed since (a pending debounce then
    /// searches the new text as usual), and keeps the selection by path if
    /// the search's rows are on screen.
    fn restart(&mut self) -> Option<Command> {
        if self.restarts >= MAX_RESTARTS {
            return None;
        }
        let sent = self.sent.clone()?;
        self.restarts += 1;
        if self.rows_seq == self.seq {
            self.reselect = Some(self.selected_paths());
        }
        Some(self.send(sent))
    }

    /// Puts the first page of search `seq` on screen, dropping the old
    /// rows and their selection (or selecting again what a restart kept).
    fn replace_rows(&mut self, rows: Vec<HitRow>) {
        self.rows = rows;
        self.rows_seq = self.seq;
        self.page_pending = false;
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
        if let Some(keep) = self.reselect.take() {
            let keep: BTreeSet<&str> = keep.iter().map(String::as_str).collect();
            self.selected = (0..self.rows.len())
                .filter(|&i| keep.contains(self.rows[i].path.as_str()))
                .collect();
            self.anchor = self.selected.first().copied();
            self.cursor = self.anchor;
        }
    }

    /// Moves the keyboard cursor by `by` rows (clamped to the loaded rows).
    /// Without `extend` only the new row is selected and becomes the
    /// anchor; with it the selection runs from the anchor to the new row.
    fn move_cursor(&mut self, by: isize, extend: bool) -> Option<Command> {
        let last = self.rows.len().checked_sub(1)?;
        let to = match self.cursor {
            None => 0,
            Some(c) => c.saturating_add_signed(by).min(last),
        };
        self.cursor = Some(to);
        if extend {
            let anchor = *self.anchor.get_or_insert(to);
            self.selected = (anchor.min(to)..=anchor.max(to)).collect();
        } else {
            self.selected = BTreeSet::from([to]);
            self.anchor = Some(to);
        }
        None
    }

    fn status(&self, indexed: u64, ms: u32, stale: bool) -> String {
        let mut line = t(self.lang, Msg::UiStatus)
            .replace("{shown}", &self.rows.len().to_string())
            .replace("{total}", &self.total.to_string())
            .replace("{indexed}", &indexed.to_string())
            .replace("{ms}", &ms.to_string());
        if stale {
            line.push_str(t(self.lang, Msg::SummaryStaleGeneric));
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn row(path: &str) -> HitRow {
        HitRow {
            path: path.to_string(),
            name_start: path.rfind('\\').map_or(0, |i| i as u32 + 1),
            size: 1,
            mtime: 0,
            ctime: 0,
            is_dir: false,
            stale: false,
        }
    }

    fn results(seq: u64, offset: u32, next_offset: u32, total: u64, paths: &[String]) -> Response {
        Response::Results {
            seq,
            offset,
            next_offset,
            total,
            rows: paths.iter().map(|p| row(p)).collect(),
            suggestions: Vec::new(),
            elapsed_ms: 7,
            indexed: 123_456,
            stale: false,
        }
    }

    fn paths(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!(r"C:\{prefix}\f{i}.txt")).collect()
    }

    /// Sends a search for `q` and returns its seq.
    fn search(s: &mut UiState, q: &str) -> u64 {
        let now = Instant::now();
        assert_eq!(s.set_query(q.to_string(), now), None);
        match s.tick(now + DEBOUNCE) {
            Some(Command::Search(req)) => req.seq,
            other => panic!("expected a search, got {other:?}"),
        }
    }

    /// A state showing `n` rows of one search.
    fn with_rows(n: usize) -> (UiState, Vec<String>) {
        let mut s = UiState::new(Lang::En);
        let seq = search(&mut s, "f");
        let p = paths("d", n);
        assert_eq!(s.on_results(results(seq, 0, n as u32, n as u64, &p)), None);
        (s, p)
    }

    #[test]
    fn debounce_fires_once_after_quiet() {
        let mut s = UiState::new(Lang::Ms);
        let t0 = Instant::now();
        assert_eq!(s.set_query("a".into(), t0), None);
        assert_eq!(s.tick(t0 + 30 * MS), None);
        assert_eq!(s.set_query("ab".into(), t0 + 40 * MS), None);
        // 60 ms after the first key but only 50 after the last.
        assert_eq!(s.tick(t0 + 90 * MS), None);
        let Some(Command::Search(req)) = s.tick(t0 + 100 * MS) else {
            panic!("the search should fire 60 ms after the last key");
        };
        assert_eq!(req.query, "ab");
        assert_eq!(req.seq, 1);
        assert_eq!(req.page, PAGE);
        assert_eq!(req.lang, Lang::Ms);
        assert_eq!(s.seq, 1);
        assert_eq!(s.search_due(), None);
        assert_eq!(s.tick(t0 + 200 * MS), None);
        assert_eq!(s.tick(t0 + 900 * MS), None);
    }

    #[test]
    fn same_query_again_is_not_searched_twice() {
        let mut s = UiState::new(Lang::En);
        let seq = search(&mut s, "ab");
        let t0 = Instant::now();
        // "ab", backspace, "b" within the debounce: the query is unchanged.
        assert_eq!(s.set_query("a".into(), t0), None);
        assert_eq!(s.set_query("ab".into(), t0 + 10 * MS), None);
        assert_eq!(s.tick(t0 + 100 * MS), None);
        assert_eq!(s.seq, seq);
        // search_now always searches.
        assert!(
            matches!(s.search_now(), Command::Search(r) if r.seq == seq + 1 && r.query == "ab")
        );
    }

    #[test]
    fn stale_results_ignored() {
        let mut s = UiState::new(Lang::En);
        let first = search(&mut s, "a");
        let second = search(&mut s, "ab");
        assert_eq!(second, first + 1);
        let late = paths("old", 3);
        assert_eq!(s.on_results(results(first, 0, 3, 3, &late)), None);
        assert!(s.rows.is_empty());
        assert_eq!(s.total, 0);
        // An empty error for the old search must not restart anything.
        assert_eq!(
            s.on_results(Response::Error {
                seq: first,
                message: String::new()
            }),
            None
        );
        assert_eq!(s.seq, second);
        let fresh = paths("new", 2);
        assert_eq!(s.on_results(results(second, 0, 2, 2, &fresh)), None);
        assert_eq!(s.rows.len(), 2);
        assert_eq!(s.rows[0].path, fresh[0]);
        assert_eq!(s.total, 2);
    }

    #[test]
    fn rows_stay_until_the_new_first_page() {
        let (mut s, p) = with_rows(5);
        s.click(1, false, false);
        let seq = search(&mut s, "g");
        // Still showing (and acting on) the old rows.
        assert_eq!(s.rows.len(), 5);
        assert_eq!(
            s.on_key(Key::Enter),
            Some(Command::Open(vec![p[1].clone()]))
        );
        // But no page of the old search is asked for.
        assert_eq!(s.need_rows(0..5), None);
        let fresh = paths("g", 1);
        assert_eq!(s.on_results(results(seq, 0, 1, 1, &fresh)), None);
        assert_eq!(s.rows.len(), 1);
        assert!(s.selected.is_empty());
        assert_eq!(s.anchor, None);
    }

    #[test]
    fn page_requested_near_end_only_once() {
        let mut s = UiState::new(Lang::En);
        let seq = search(&mut s, "a");
        let p = paths("a", 1000);
        assert_eq!(s.on_results(results(seq, 0, 1000, 5000, &p)), None);
        assert_eq!(s.need_rows(0..50), None);
        assert_eq!(s.need_rows(700..750), None);
        assert_eq!(
            s.need_rows(790..830),
            Some(Command::Page {
                seq,
                offset: 1000,
                count: PAGE
            })
        );
        assert_eq!(s.need_rows(800..850), None);
        assert_eq!(s.need_rows(950..1000), None);
        // The page skipped hidden positions: it covers 1000..2100.
        let p2 = paths("b", 1000);
        assert_eq!(s.on_results(results(seq, 1000, 2100, 5000, &p2)), None);
        assert_eq!(s.rows.len(), 2000);
        assert_eq!(s.rows[1000].path, p2[0]);
        // A repeat of an answered page is dropped.
        assert_eq!(s.on_results(results(seq, 1000, 2100, 5000, &p2)), None);
        assert_eq!(s.rows.len(), 2000);
        assert_eq!(
            s.need_rows(1800..1850),
            Some(Command::Page {
                seq,
                offset: 2100,
                count: PAGE
            })
        );
    }

    #[test]
    fn no_page_after_the_last() {
        let mut s = UiState::new(Lang::En);
        let seq = search(&mut s, "a");
        // Positions 0..10, two of them hidden: every position is covered.
        let p = paths("a", 8);
        assert_eq!(s.on_results(results(seq, 0, 10, 10, &p)), None);
        assert_eq!(s.need_rows(0..8), None);

        // A page that makes no progress ends the paging too.
        let seq = search(&mut s, "b");
        let p = paths("b", 1000);
        assert_eq!(s.on_results(results(seq, 0, 1000, 3000, &p)), None);
        assert!(s.need_rows(900..1000).is_some());
        assert_eq!(s.on_results(results(seq, 1000, 1000, 3000, &[])), None);
        assert_eq!(s.need_rows(900..1000), None);
    }

    #[test]
    fn keys_map_to_commands() {
        let (mut s, p) = with_rows(3);
        assert_eq!(s.on_key(Key::Enter), None, "nothing is selected");
        s.click(2, false, false);
        s.click(0, true, false);
        let both = vec![p[0].clone(), p[2].clone()];
        assert_eq!(s.on_key(Key::Enter), Some(Command::Open(both.clone())));
        assert_eq!(
            s.on_key(Key::CtrlEnter),
            Some(Command::OpenFolder(p[0].clone()))
        );
        assert_eq!(s.on_key(Key::CtrlC), Some(Command::CopyFiles(both.clone())));
        assert_eq!(
            s.on_key(Key::CtrlShiftC),
            Some(Command::CopyPaths(both.clone()))
        );
        assert_eq!(s.on_key(Key::Delete), Some(Command::Recycle(both)));
        assert_eq!(s.on_key(Key::Esc), Some(Command::Hide));
        s.selected.clear();
        for k in [Key::CtrlEnter, Key::CtrlC, Key::CtrlShiftC, Key::Delete] {
            assert_eq!(s.on_key(k), None, "{k:?} with nothing selected");
        }
        assert_eq!(s.on_key(Key::Esc), Some(Command::Hide));
    }

    #[test]
    fn arrow_keys_move_and_extend_the_selection() {
        let (mut s, _) = with_rows(50);
        s.page_rows = 10;
        assert_eq!(s.on_key(Key::Down), None);
        assert_eq!(s.selected, BTreeSet::from([0]));
        assert_eq!(s.on_key(Key::Down), None);
        assert_eq!(s.selected, BTreeSet::from([1]));
        assert_eq!(s.cursor(), Some(1));
        assert_eq!(s.on_key(Key::ShiftDown), None);
        assert_eq!(s.on_key(Key::ShiftDown), None);
        assert_eq!(s.selected, BTreeSet::from([1, 2, 3]));
        assert_eq!(s.anchor, Some(1));
        assert_eq!(s.on_key(Key::ShiftUp), None);
        assert_eq!(s.selected, BTreeSet::from([1, 2]));
        assert_eq!(s.on_key(Key::PageDown), None);
        assert_eq!(s.selected, BTreeSet::from([12]));
        assert_eq!(s.on_key(Key::End), None);
        assert_eq!(s.selected, BTreeSet::from([49]));
        assert_eq!(s.on_key(Key::Down), None);
        assert_eq!(s.cursor(), Some(49), "stops at the last loaded row");
        assert_eq!(s.on_key(Key::PageUp), None);
        assert_eq!(s.selected, BTreeSet::from([39]));
        assert_eq!(s.on_key(Key::Home), None);
        assert_eq!(s.selected, BTreeSet::from([0]));
        assert_eq!(s.on_key(Key::Up), None);
        assert_eq!(s.cursor(), Some(0));
        assert_eq!(s.on_key(Key::CtrlA), None);
        assert_eq!(s.selected.len(), 50);

        let mut empty = UiState::new(Lang::En);
        for k in [Key::Down, Key::Up, Key::End, Key::CtrlA, Key::ShiftDown] {
            assert_eq!(empty.on_key(k), None);
        }
        assert!(empty.selected.is_empty());
        assert_eq!(empty.cursor(), None);
    }

    #[test]
    fn shift_click_selects_range() {
        let (mut s, _) = with_rows(6);
        s.click(1, false, false);
        s.click(4, false, true);
        assert_eq!(s.selected, BTreeSet::from([1, 2, 3, 4]));
        assert_eq!(s.anchor, Some(1));
        // The anchor stays: a second Shift click replaces the range.
        s.click(0, false, true);
        assert_eq!(s.selected, BTreeSet::from([0, 1]));
        // Ctrl+Shift adds a range to the selection.
        s.click(5, true, false);
        s.click(3, true, true);
        assert_eq!(s.selected, BTreeSet::from([0, 1, 3, 4, 5]));
        // Shift with no anchor selects just the row.
        let (mut t, _) = with_rows(3);
        t.click(2, false, true);
        assert_eq!(t.selected, BTreeSet::from([2]));
        // Rows not loaded are ignored.
        t.click(9, false, false);
        assert_eq!(t.selected, BTreeSet::from([2]));
    }

    #[test]
    fn ctrl_click_toggles() {
        let (mut s, _) = with_rows(5);
        s.click(1, false, false);
        s.click(3, true, false);
        assert_eq!(s.selected, BTreeSet::from([1, 3]));
        s.click(1, true, false);
        assert_eq!(s.selected, BTreeSet::from([3]));
        assert_eq!(s.anchor, Some(1));
        s.click(2, false, false);
        assert_eq!(s.selected, BTreeSet::from([2]));
    }

    #[test]
    fn context_menu_uses_the_selection_or_the_clicked_row() {
        let (mut s, p) = with_rows(4);
        s.click(0, false, false);
        s.click(2, true, false);
        assert_eq!(
            s.context_menu(2),
            Some(Command::ContextMenu(vec![p[0].clone(), p[2].clone()]))
        );
        assert_eq!(
            s.context_menu(3),
            Some(Command::ContextMenu(vec![p[3].clone()]))
        );
        assert_eq!(s.selected, BTreeSet::from([3]));
        assert_eq!(s.context_menu(10), None);
    }

    #[test]
    fn sort_toggle_desc() {
        let mut s = UiState::new(Lang::En);
        let seq = search(&mut s, "a");
        assert_eq!((s.sort, s.descending), (SortKey::Name, false));
        let Command::Search(r) = s.sort_by(SortKey::Name) else {
            panic!("sorting searches again");
        };
        assert_eq!(
            (r.sort, r.descending, r.seq),
            (SortKey::Name, true, seq + 1)
        );
        assert_eq!(r.query, "a");
        let Command::Search(r) = s.sort_by(SortKey::Name) else {
            panic!()
        };
        assert!(!r.descending);
        let Command::Search(r) = s.sort_by(SortKey::Size) else {
            panic!()
        };
        assert_eq!(
            (r.sort, r.descending, r.seq),
            (SortKey::Size, false, seq + 3)
        );
        assert_eq!((s.sort, s.descending), (SortKey::Size, false));
        // A pending query goes out with the sort, not again after it.
        let now = Instant::now();
        assert_eq!(s.set_query("ab".into(), now), None);
        let Command::Search(r) = s.sort_by(SortKey::Size) else {
            panic!()
        };
        assert_eq!(r.query, "ab");
        assert_eq!(s.tick(now + 10 * DEBOUNCE), None);
    }

    #[test]
    fn memory_bounded() {
        let mut s = UiState::new(Lang::En);
        let mut now = Instant::now();
        let mut last = Vec::new();
        for i in 0..500 {
            assert_eq!(s.set_query(format!("q{i}"), now), None);
            now += DEBOUNCE;
            let Some(Command::Search(req)) = s.tick(now) else {
                panic!("query {i} was not searched");
            };
            last = paths(&format!("q{i}"), 1000);
            assert_eq!(s.on_results(results(req.seq, 0, 1000, 9000, &last)), None);
            if req.seq > 1 {
                // A late answer to the previous query.
                let old = paths("late", 1000);
                assert_eq!(
                    s.on_results(results(req.seq - 1, 0, 1000, 9000, &old)),
                    None
                );
            }
            assert!(s.rows.len() <= 1000);
        }
        assert_eq!(s.rows.len(), 1000);
        assert!(s.rows.capacity() < 2000);
        assert!(s.rows.iter().zip(&last).all(|(r, p)| &r.path == p));
    }

    #[test]
    fn empty_error_restarts_silently_and_keeps_the_selection() {
        let mut s = UiState::new(Lang::En);
        let seq = search(&mut s, "a");
        let p = paths("a", 1000);
        assert_eq!(s.on_results(results(seq, 0, 1000, 3000, &p)), None);
        s.click(3, false, false);
        s.click(5, true, false);
        let status = s.status_line.clone();
        let Some(Command::Page { offset, .. }) = s.need_rows(900..1000) else {
            panic!("expected a page");
        };
        assert_eq!(offset, 1000);
        // The indexer swapped a volume and forgot the kept results.
        let Some(Command::Search(req)) = s.on_results(Response::Error {
            seq,
            message: String::new(),
        }) else {
            panic!("an empty error should search again");
        };
        assert_eq!(req.seq, seq + 1);
        assert_eq!(req.query, "a");
        assert_eq!(req.page, PAGE);
        // Nothing changes on screen meanwhile.
        assert_eq!(s.rows.len(), 1000);
        assert_eq!(s.status_line, status);
        assert_eq!(s.selected, BTreeSet::from([3, 5]));
        assert_eq!(s.need_rows(900..1000), None);
        // The new attempt has one more row at the top.
        let mut q = vec![r"C:\a\new.txt".to_string()];
        q.extend(p.iter().take(999).cloned());
        assert_eq!(s.on_results(results(req.seq, 0, 1000, 3001, &q)), None);
        assert_eq!(s.rows.len(), 1000);
        assert_eq!(s.rows[0].path, q[0]);
        assert_eq!(s.selected, BTreeSet::from([4, 6]), "selected again by path");
        let paths: Vec<_> = s.rows.iter().map(|r| r.path.as_str()).collect();
        let unique: BTreeSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len(), "no row appears twice");
        // Paging carries on from the new attempt.
        assert_eq!(
            s.need_rows(900..1000),
            Some(Command::Page {
                seq: req.seq,
                offset: 1000,
                count: PAGE
            })
        );
    }

    #[test]
    fn restarts_give_up_when_the_indexer_keeps_dropping_the_search() {
        let mut s = UiState::new(Lang::En);
        let mut seq = search(&mut s, "a");
        for _ in 0..MAX_RESTARTS {
            let empty = Response::Error {
                seq,
                message: String::new(),
            };
            let Some(Command::Search(req)) = s.on_results(empty) else {
                panic!("expected a restart");
            };
            seq = req.seq;
        }
        let empty = Response::Error {
            seq,
            message: String::new(),
        };
        assert_eq!(s.on_results(empty), None);
        // A new search starts counting again.
        let seq = search(&mut s, "b");
        let empty = Response::Error {
            seq,
            message: String::new(),
        };
        assert!(s.on_results(empty).is_some());
    }

    #[test]
    fn error_message_is_shown_and_rows_cleared() {
        let (mut s, _) = with_rows(4);
        s.click(1, false, false);
        let seq = search(&mut s, "regex:(");
        let msg = "Invalid regex at position 6: unclosed group".to_string();
        assert_eq!(
            s.on_results(Response::Error {
                seq,
                message: msg.clone()
            }),
            None
        );
        assert_eq!(s.status_line, msg);
        assert!(s.rows.is_empty());
        assert!(s.selected.is_empty());
        assert_eq!(s.total, 0);
        assert_eq!(s.need_rows(0..10), None);
    }

    #[test]
    fn status_line_is_bilingual() {
        let mut s = UiState::new(Lang::Ms);
        let seq = search(&mut s, "a");
        let p = paths("a", 1000);
        assert_eq!(s.on_results(results(seq, 0, 1000, 2500, &p)), None);
        assert_eq!(
            s.status_line,
            "1000 daripada 2500 hasil · 123456 fail diindeks · 7 ms"
        );
        // The shown count follows the loaded pages.
        let _ = s.need_rows(900..1000);
        let p2 = paths("b", 500);
        assert_eq!(s.on_results(results(seq, 1000, 1500, 2500, &p2)), None);
        assert!(s.status_line.starts_with("1500 daripada 2500 hasil"));

        let mut e = UiState::new(Lang::En);
        let seq = search(&mut e, "a");
        let Response::Results { rows, .. } = results(seq, 0, 2, 2, &paths("a", 2)) else {
            unreachable!()
        };
        let stale = Response::Results {
            seq,
            offset: 0,
            next_offset: 2,
            total: 2,
            rows,
            suggestions: vec!["alpha".into()],
            elapsed_ms: 12,
            indexed: 99,
            stale: true,
        };
        assert_eq!(e.on_results(stale), None);
        assert_eq!(
            e.status_line,
            "2 of 2 results · 99 files indexed · 12 ms · results may be stale"
        );
        assert_eq!(e.suggestions, vec!["alpha".to_string()]);
    }

    #[test]
    fn status_answer_sets_the_stale_banner() {
        let vol = |root: &str, stale: bool| cari_ipc::proto::VolumeStatus {
            root: root.into(),
            fs: "NTFS".into(),
            entries: 1,
            fast: true,
            stale,
            index_age_s: None,
            live: true,
            warnings: Vec::new(),
        };
        let mut s = UiState::new(Lang::En);
        let st = Response::Status {
            volumes: vec![vol(r"C:\", false), vol(r"E:\", true)],
        };
        assert_eq!(s.on_results(st), None);
        assert_eq!(s.banner, Some(Banner::Stale(vec![r"E:\".into()])));
        let st = Response::Status {
            volumes: vec![vol(r"C:\", false)],
        };
        assert_eq!(s.on_results(st.clone()), None);
        assert_eq!(s.banner, None);
        // A connection banner is more important than staleness.
        s.banner = Some(Banner::SlowMode);
        let st2 = Response::Status {
            volumes: vec![vol(r"E:\", true)],
        };
        assert_eq!(s.on_results(st2), None);
        assert_eq!(s.banner, Some(Banner::SlowMode));
        assert_eq!(s.on_results(st), None);
        assert_eq!(s.banner, Some(Banner::SlowMode));
    }

    #[test]
    fn options_go_into_the_search() {
        let mut s = UiState::new(Lang::En);
        s.show_all = true;
        s.show_system = true;
        let Command::Search(r) = s.search_now() else {
            panic!()
        };
        assert!(r.show_all && r.show_system);
        assert_eq!(r.query, "");
        assert_eq!(r.seq, 1);
    }
}
