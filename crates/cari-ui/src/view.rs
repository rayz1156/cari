//! The search window (spec §7.6): the query box, the slow-mode and other
//! banners, the virtual results table and the status line.
//!
//! [`View`] holds no backend and no shell: it turns input and backend
//! [`Event`]s into [`Action`]s, which the app carries out. That keeps it
//! testable with a headless egui context.
//!
//! # Keys
//!
//! While the query box has focus it keeps its editing keys (Delete,
//! Ctrl+A, Home, End, Shift+arrows, Ctrl+C); only Up/Down, PageUp/PageDown,
//! Enter, Ctrl+Enter, Ctrl+Shift+C and Esc reach the results. Once the list
//! has focus (a row was clicked) every results key applies, so Delete
//! recycles only then. See [`route_key`].
//!
//! # Mouse
//!
//! A right-click asks for Explorer's context menu; pressing on a row and
//! moving more than [`DRAG_START`] drags the selected rows out of the
//! window ([`Action::DragOut`]).

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use cari_core::i18n::{Lang, Msg, month_short, t};
use cari_core::search::SortKey;
use cari_ipc::proto::{HitRow, Request, Response};
use chrono::{DateTime, Datelike, Local};
use eframe::egui::{self, Key as EKey, Modifiers};
use egui_extras::{Column, TableBuilder};

use crate::backend::{Event, LaunchProblem, Mode, Problem};
use crate::state::{Banner, Command, Key, UiState};

/// FILETIME ticks (100 ns) between 1601-01-01 and 1970-01-01.
const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

/// A size as shown in the Saiz column: "1,5 KB" in BM, "1.5 KB" in English.
/// One decimal below 10 of a unit, none from 10 up ("48 KB").
pub fn format_size(lang: Lang, bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let text = if value < 10.0 {
        let tenths = (value * 10.0).round() / 10.0;
        if tenths.fract() == 0.0 {
            format!("{tenths:.0}")
        } else {
            format!("{tenths:.1}")
        }
    } else {
        format!("{value:.0}")
    };
    let text = match lang {
        Lang::Ms => text.replace('.', ","),
        Lang::En => text,
    };
    format!("{text} {}", UNITS[unit])
}

/// When an entry was changed, as shown in the Diubah column: relative
/// within a week ("2 hari" / "2 days"), else the date ("12 Dis", with the
/// year when it is not this year). Empty when the time is unknown.
pub fn format_modified(lang: Lang, filetime: i64, now: DateTime<Local>) -> String {
    let Some(when) = from_filetime(filetime) else {
        return String::new();
    };
    let age = now.signed_duration_since(when);
    let n = |m: Msg, v: i64| t(lang, m).replace("{n}", &v.to_string());
    if age >= chrono::Duration::zero() && age < chrono::Duration::days(7) {
        return if age < chrono::Duration::minutes(1) {
            t(lang, Msg::UiAgoNow).to_string()
        } else if age < chrono::Duration::hours(1) {
            n(Msg::UiAgoMinutes, age.num_minutes())
        } else if age < chrono::Duration::days(1) {
            n(Msg::UiAgoHours, age.num_hours())
        } else if age.num_days() == 1 {
            t(lang, Msg::UiAgoDay).to_string()
        } else {
            n(Msg::UiAgoDays, age.num_days())
        };
    }
    let month = month_short(lang, when.month());
    if when.year() == now.year() {
        format!("{} {month}", when.day())
    } else {
        format!("{} {month} {}", when.day(), when.year())
    }
}

/// A FILETIME as local time; `None` when unknown (0 or less, or out of
/// range).
fn from_filetime(filetime: i64) -> Option<DateTime<Local>> {
    if filetime <= 0 {
        return None;
    }
    let ticks = filetime.checked_sub(FILETIME_UNIX_EPOCH)?;
    let secs = ticks.div_euclid(10_000_000);
    let nanos = (ticks.rem_euclid(10_000_000) * 100) as u32;
    let utc = DateTime::from_timestamp(secs, nanos)?;
    Some(utc.with_timezone(&Local))
}

/// Wait after a file was put in the Recycle Bin before the results are
/// searched again (the indexer needs a moment to see the change).
pub const REFRESH_AFTER_RECYCLE: Duration = Duration::from_secs(1);

/// How far (points) the pointer moves, button held on a row, before the
/// rows are dragged out of the window.
pub const DRAG_START: f32 = 6.0;

/// The shell's icon for an extension (no dot, lower case; empty for none)
/// or a folder, as (width, height, RGBA).
pub type IconFn = fn(&str, bool) -> Option<(u32, u32, Vec<u8>)>;

/// The longest extension with an icon of its own; others share the
/// plain file icon.
const MAX_ICON_EXT: usize = 16;
/// Icons kept before the cache starts over.
const MAX_ICONS: usize = 512;
/// Shown size of a row icon, in points.
const ICON_SIZE: f32 = 16.0;

/// Something the window asks of the rest of the program.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// For the backend.
    Backend(Request),
    /// For the shell (open, copy, recycle, menu) or the window (hide).
    Shell(Command),
    /// The slow-mode banner's button: start the elevated indexer.
    LaunchElevated,
    /// The ⚙ button.
    OpenSettings,
    /// Drag these files out of the window (the button is held now).
    DragOut(Vec<String>),
}

/// The search window, minus the backend and the shell.
pub struct View {
    pub state: UiState,
    /// The backend answering, once one is ready.
    mode: Option<Mode>,
    /// A one-line message under the banner (a failed action or launch).
    notice: Option<String>,
    /// "Updated to {version}", at the end of the status line until the
    /// window is next hidden.
    update_notice: Option<String>,
    /// The banner's button launched the indexer; waiting for it.
    launching: bool,
    /// The results list has the keyboard (a row was clicked since the
    /// query box last had focus).
    list_active: bool,
    /// The optional Dicipta column is shown.
    show_created: bool,
    /// When the results are searched again after a Recycle.
    refresh_at: Option<Instant>,
    /// A row to scroll into view on the next frame.
    scroll_to: Option<usize>,
    /// Give the query box focus on the next frame.
    focus_query: bool,
    query_id: egui::Id,
    /// Where row icons come from; glyphs without.
    icons: Option<IconFn>,
    /// Icon textures by (extension, is folder); `None` when the shell had
    /// none.
    icon_cache: HashMap<(String, bool), Option<egui::TextureHandle>>,
    /// A drag may start: false from a drag's start until the pointer is
    /// seen released (DoDragDrop swallows the release egui would see).
    drag_armed: bool,
}

impl View {
    pub fn new(lang: Lang) -> View {
        View {
            state: UiState::new(lang),
            mode: None,
            notice: None,
            update_notice: None,
            launching: false,
            list_active: false,
            show_created: false,
            refresh_at: None,
            scroll_to: None,
            focus_query: true,
            query_id: egui::Id::unique("cari-query"),
            icons: None,
            icon_cache: HashMap::new(),
            drag_armed: true,
        }
    }

    /// Rows show the shell's icons from `f` (cached per extension).
    pub fn set_icons(&mut self, f: IconFn) {
        self.icons = Some(f);
        self.icon_cache.clear();
    }

    /// A drag out of the window ended; `dropped` when files went
    /// somewhere, so the results are searched again shortly (a move takes
    /// them away).
    pub fn drag_ended(&mut self, dropped: bool, now: Instant) {
        if dropped {
            self.refresh_soon(now);
        }
    }

    /// A launch from the banner is under way (its button is disabled).
    pub fn launching(&self) -> bool {
        self.launching
    }

    /// The backend answering, `None` until one is ready.
    pub fn mode(&self) -> Option<Mode> {
        self.mode
    }

    /// The message under the banner, if any.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn set_notice(&mut self, text: String) {
        self.notice = Some(text);
    }

    /// Shows `text` (the update notice) in the status line.
    pub fn set_update_notice(&mut self, text: String) {
        self.update_notice = Some(text);
    }

    /// The window was hidden: the update notice has been seen.
    pub fn clear_update_notice(&mut self) {
        self.update_notice = None;
    }

    /// The status line as drawn.
    pub fn status_text(&self) -> String {
        let lang = self.state.lang;
        let status = if self.mode.is_none() && self.state.status_line.is_empty() {
            t(lang, Msg::UiLoading)
        } else {
            self.state.status_line.as_str()
        };
        match &self.update_notice {
            Some(n) if status.is_empty() => n.clone(),
            Some(n) => format!("{status} · {n}"),
            None => status.to_string(),
        }
    }

    /// The query box gets focus on the next frame (the window was shown).
    pub fn focus_query(&mut self) {
        self.focus_query = true;
        self.list_active = false;
    }

    /// Whether the Dicipta column is shown.
    pub fn shows_created(&self) -> bool {
        self.show_created
    }

    pub fn set_show_created(&mut self, show: bool) {
        self.show_created = show;
    }

    /// Puts `q` in the query box and searches it at once.
    pub fn search_now(&mut self, q: String) -> Vec<Action> {
        self.state.query = q;
        let c = self.state.search_now();
        let mut out = Vec::new();
        emit(c, &mut out);
        out
    }

    /// Enter opened only `opened` of the `total` selected files: says so
    /// under the banner (a notice, not a failure).
    pub fn opened_some(&mut self, opened: usize, total: usize) {
        self.notice = Some(
            t(self.state.lang, Msg::UiOpenedSome)
                .replace("{n}", &opened.to_string())
                .replace("{total}", &total.to_string()),
        );
    }

    /// A shell action failed: says so under the banner.
    pub fn action_failed(&mut self, detail: &str) {
        self.notice = Some(t(self.state.lang, Msg::UiActionFailed).replace("{detail}", detail));
    }

    /// Files were put in the Recycle Bin: search again shortly, so they
    /// leave the list.
    pub fn refresh_soon(&mut self, now: Instant) {
        self.refresh_at = Some(now + REFRESH_AFTER_RECYCLE);
    }

    /// An event from the backend worker.
    pub fn on_event(&mut self, ev: Event) -> Vec<Action> {
        let mut out = Vec::new();
        match ev {
            Event::Response(r) => {
                // A first page marked stale: ask which volumes, for the
                // banner.
                let ask_status = matches!(
                    &r,
                    Response::Results { seq, offset: 0, stale: true, .. } if *seq == self.state.seq
                );
                if let Some(c) = self.state.on_results(r) {
                    emit(c, &mut out);
                }
                if ask_status {
                    out.push(Action::Backend(Request::Status));
                }
            }
            Event::Ready { mode, restart } => {
                self.mode = Some(mode);
                self.launching = false;
                // Slow mode: this process's index, or an indexer that is not
                // elevated (spec §7.3).
                self.state.banner =
                    matches!(mode, Mode::Local | Mode::Slow).then_some(Banner::SlowMode);
                if restart && let Some(c) = self.state.restart() {
                    emit(c, &mut out);
                }
            }
            Event::Lost => self.state.banner = Some(Banner::IndexerLost),
            Event::Launching => self.launching = true,
            Event::Problem(p) => {
                let lang = self.state.lang;
                self.notice = Some(match p {
                    Problem::PipeTaken => t(lang, Msg::UiPipeTaken).to_string(),
                    Problem::SearchTooSlow => t(lang, Msg::UiSearchTooSlow).to_string(),
                    Problem::OldIndexer { stopped: true } => {
                        t(lang, Msg::UiOldIndexerStopped).to_string()
                    }
                    Problem::OldIndexer { stopped: false } => {
                        t(lang, Msg::UiOldIndexerRunning).to_string()
                    }
                    Problem::LocalLoadFailed(d) => {
                        t(lang, Msg::UiLocalLoadFailed).replace("{detail}", &d)
                    }
                });
            }
            Event::LaunchFailed(p) => {
                self.launching = false;
                let lang = self.state.lang;
                self.notice = Some(match p {
                    LaunchProblem::Refused => t(lang, Msg::UiLaunchRefused).to_string(),
                    LaunchProblem::NoAnswer => t(lang, Msg::UiLaunchNoAnswer).to_string(),
                    LaunchProblem::Failed(d) => {
                        t(lang, Msg::UiLaunchFailed).replace("{detail}", &d)
                    }
                    LaunchProblem::Exited {
                        code,
                        reason: Some(r),
                    } => t(lang, Msg::UiIndexerExited)
                        .replace("{code}", &code.to_string())
                        .replace("{reason}", &r),
                    LaunchProblem::Exited { code, reason: None } => {
                        t(lang, Msg::UiIndexerExitedNoReason).replace("{code}", &code.to_string())
                    }
                });
            }
        }
        out
    }

    /// Draws one frame at time `now` and returns what it asks for.
    pub fn ui(&mut self, ui: &mut egui::Ui, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        let ctx = ui.ctx().clone();
        let lang = self.state.lang;

        let query_focused = ctx.memory(|m| m.has_focus(self.query_id));
        if query_focused {
            self.list_active = false;
        }
        for k in take_keys(&ctx, query_focused, self.list_active) {
            if let Some(c) = self.state.on_key(k) {
                emit(c, &mut out);
            }
            if matches!(
                k,
                Key::Up
                    | Key::Down
                    | Key::ShiftUp
                    | Key::ShiftDown
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Home
                    | Key::End
            ) {
                self.scroll_to = self.state.cursor();
            }
        }

        if let Some(c) = self.state.tick(now) {
            emit(c, &mut out);
        }
        if let Some(due) = self.state.search_due() {
            ctx.request_repaint_after(due.saturating_duration_since(now));
        }
        if let Some(at) = self.refresh_at {
            if now >= at {
                self.refresh_at = None;
                if let Some(c) = self.state.restart() {
                    emit(c, &mut out);
                }
            } else {
                ctx.request_repaint_after(at - now);
            }
        }

        egui::Panel::top("cari-top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("⚙")
                        .on_hover_text(t(lang, Msg::UiSettings))
                        .clicked()
                    {
                        out.push(Action::OpenSettings);
                    }
                    let mut q = self.state.query.clone();
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut q)
                            .id(self.query_id)
                            .hint_text(t(lang, Msg::UiSearchHint))
                            .desired_width(f32::INFINITY),
                    );
                    if r.changed() {
                        self.notice = None;
                        if let Some(c) = self.state.set_query(q, now) {
                            emit(c, &mut out);
                        }
                    }
                    if std::mem::take(&mut self.focus_query) {
                        r.request_focus();
                    }
                });
            });
            self.banner(ui, &mut out);
            if let Some(n) = &self.notice {
                ui.colored_label(ui.visuals().warn_fg_color, n);
            }
            ui.add_space(2.0);
        });

        egui::Panel::bottom("cari-status").show(ui, |ui| {
            ui.label(self.status_text());
        });

        egui::CentralPanel::default().show(ui, |ui| self.table(ui, &mut out));
        out
    }

    fn banner(&self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let lang = self.state.lang;
        let warn = ui.visuals().warn_fg_color;
        match &self.state.banner {
            Some(Banner::SlowMode) => {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(warn, t(lang, Msg::UiSlowMode));
                    let button = egui::Button::new(t(lang, Msg::UiRunAsAdmin));
                    if ui.add_enabled(!self.launching, button).clicked() {
                        out.push(Action::LaunchElevated);
                    }
                    if self.launching {
                        ui.label(t(lang, Msg::UiLaunching));
                    }
                });
            }
            Some(Banner::IndexerLost) => {
                ui.colored_label(warn, t(lang, Msg::UiIndexerLost));
            }
            Some(Banner::Stale(roots)) => {
                let text = t(lang, Msg::UiStaleRoots).replace("{roots}", &roots.join(", "));
                ui.colored_label(warn, text);
            }
            None => {}
        }
    }

    /// The results: a virtual table that lays out only the rows in view.
    fn table(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let lang = self.state.lang;
        let now = Local::now();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        let modifiers = ui.input(|i| i.modifiers);

        let mut columns: Vec<(Msg, Option<SortKey>)> = vec![
            (Msg::UiColName, Some(SortKey::Name)),
            (Msg::UiColPath, Some(SortKey::Path)),
            (Msg::UiColSize, Some(SortKey::Size)),
            (Msg::UiColModified, Some(SortKey::Modified)),
        ];
        if self.show_created {
            // The index cannot sort by creation time.
            columns.push((Msg::UiColCreated, None));
        }

        let mut table = TableBuilder::new(ui)
            .id_salt("cari-results")
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click_and_drag())
            .auto_shrink(false)
            // Keyboard jumps land at once.
            .animate_scrolling(false)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(240.0).at_least(80.0).clip(true))
            .column(Column::remainder().at_least(80.0).clip(true))
            .column(Column::initial(80.0).at_least(50.0).clip(true))
            .column(Column::initial(100.0).at_least(60.0).clip(true));
        if self.show_created {
            table = table.column(Column::initial(100.0).at_least(60.0).clip(true));
        }
        if let Some(row) = self.scroll_to.take() {
            table = table.scroll_to_row(row, None);
        }

        let mut sort_click = None;
        let mut show_created = self.show_created;
        let mut clicked = None;
        let mut double = None;
        let mut context = None;
        let mut dragged = None;
        let mut visible: Option<Range<usize>> = None;
        let state = &self.state;
        let icons = self.icons;
        let icon_cache = &mut self.icon_cache;

        table
            .header(row_h, |mut header| {
                for (msg, key) in &columns {
                    header.col(|ui| {
                        let mut label = t(lang, *msg).to_string();
                        if key.is_some() && *key == Some(state.sort) {
                            label.push_str(if state.descending { " ▼" } else { " ▲" });
                        }
                        let r = ui.add(
                            egui::Label::new(egui::RichText::new(label).strong())
                                .selectable(false)
                                .sense(egui::Sense::click()),
                        );
                        if r.clicked()
                            && let Some(k) = key
                        {
                            sort_click = Some(*k);
                        }
                        r.context_menu(|ui| {
                            ui.checkbox(&mut show_created, t(lang, Msg::UiShowCreated));
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, state.rows.len(), |mut row| {
                    let i = row.index();
                    visible = Some(match visible.take() {
                        Some(v) => v.start.min(i)..v.end.max(i + 1),
                        None => i..i + 1,
                    });
                    let hit = &state.rows[i];
                    let (name, dir) = split_path(hit);
                    row.set_selected(state.selected.contains(&i));
                    row.col(|ui| {
                        let icon = icons.and_then(|f| {
                            icon_texture(icon_cache, f, ui.ctx(), icon_ext(name), hit.is_dir)
                        });
                        match icon {
                            Some(tex) => {
                                ui.add(egui::Image::new((
                                    tex.id(),
                                    egui::vec2(ICON_SIZE, ICON_SIZE),
                                )));
                                ui.add(egui::Label::new(name).truncate().selectable(false));
                            }
                            None => {
                                let glyph = if hit.is_dir { "🗀" } else { "🗋" };
                                ui.add(
                                    egui::Label::new(format!("{glyph} {name}"))
                                        .truncate()
                                        .selectable(false),
                                );
                            }
                        }
                    });
                    cell(&mut row, dir.to_string());
                    cell(
                        &mut row,
                        if hit.is_dir {
                            String::new()
                        } else {
                            format_size(lang, hit.size)
                        },
                    );
                    cell(&mut row, format_modified(lang, hit.mtime, now));
                    if show_created {
                        cell(&mut row, format_modified(lang, hit.ctime, now));
                    }
                    let r = row.response();
                    if r.double_clicked() {
                        double = Some(i);
                    } else if r.clicked() {
                        clicked = Some(i);
                    }
                    if r.secondary_clicked() {
                        context = Some(i);
                    }
                    if r.dragged_by(egui::PointerButton::Primary) {
                        dragged = Some(i);
                    }
                });
            });

        self.show_created = show_created;
        if let Some(k) = sort_click {
            emit(self.state.sort_by(k), out);
        }
        if let Some(i) = clicked.or(double).or(context) {
            self.list_active = true;
            ui.memory_mut(|m| m.surrender_focus(self.query_id));
            if Some(i) == clicked {
                self.state.click(i, modifiers.command, modifiers.shift);
            }
        }
        if let Some(i) = double {
            self.state.click(i, false, false);
            if let Some(c) = self.state.on_key(Key::Enter) {
                emit(c, out);
            }
        }
        if let Some(i) = context
            && let Some(c) = self.state.context_menu(i)
        {
            emit(c, out);
        }
        self.drag_out(ui, dragged, out);
        if let Some(v) = visible {
            self.state.page_rows = v.len().max(1);
            if let Some(c) = self.state.need_rows(v) {
                emit(c, out);
            }
        }
    }
}

impl View {
    /// Starts dragging rows out once the pointer, held on row `dragged`,
    /// has moved [`DRAG_START`] from where it was pressed. A row that is
    /// not selected becomes the selection first, as in Explorer.
    fn drag_out(&mut self, ui: &egui::Ui, dragged: Option<usize>, out: &mut Vec<Action>) {
        let (down, origin, at) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.press_origin(),
                i.pointer.latest_pos(),
            )
        });
        if !down {
            self.drag_armed = true;
            return;
        }
        let (Some(row), true, Some(origin), Some(at)) = (dragged, self.drag_armed, origin, at)
        else {
            return;
        };
        if origin.distance(at) <= DRAG_START || row >= self.state.rows.len() {
            return;
        }
        self.drag_armed = false;
        if !self.state.selected.contains(&row) {
            self.state.click(row, false, false);
        }
        self.list_active = true;
        ui.memory_mut(|m| m.surrender_focus(self.query_id));
        let paths = self.state.selected_paths();
        if !paths.is_empty() {
            out.push(Action::DragOut(paths));
        }
    }
}

/// The extension a name's icon is chosen by: after the last dot, lower
/// case; empty for none or one longer than [`MAX_ICON_EXT`].
pub fn icon_ext(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() && ext.len() <= MAX_ICON_EXT => ext.to_lowercase(),
        _ => String::new(),
    }
}

/// The texture for (ext, is_dir), made from `f` the first time.
fn icon_texture(
    cache: &mut HashMap<(String, bool), Option<egui::TextureHandle>>,
    f: IconFn,
    ctx: &egui::Context,
    ext: String,
    is_dir: bool,
) -> Option<egui::TextureHandle> {
    // Folders all look alike.
    let key = (if is_dir { String::new() } else { ext }, is_dir);
    if let Some(t) = cache.get(&key) {
        return t.clone();
    }
    if cache.len() >= MAX_ICONS {
        cache.clear();
    }
    let tex = f(&key.0, is_dir).and_then(|(w, h, rgba)| {
        let size = [w as usize, h as usize];
        (rgba.len() == size[0] * size[1] * 4).then(|| {
            let image = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
            let name = format!("cari-icon-{}-{is_dir}", key.0);
            ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
        })
    });
    cache.insert(key, tex.clone());
    tex
}

/// One table cell of plain, unselectable text, cut short when too wide.
fn cell(row: &mut egui_extras::TableRow<'_, '_>, text: String) {
    row.col(|ui| {
        ui.add(egui::Label::new(text).truncate().selectable(false));
    });
}

/// The state's command as an action: searches and pages go to the
/// backend, everything else to the shell.
fn emit(c: Command, out: &mut Vec<Action>) {
    out.push(match c {
        Command::Search(req) => Action::Backend(Request::Search(req)),
        Command::Page { seq, offset, count } => {
            Action::Backend(Request::Page { seq, offset, count })
        }
        other => Action::Shell(other),
    });
}

/// The name and the folder of a hit, for the Nama and Laluan columns. A
/// root keeps its backslash ("C:\"); other folders lose the trailing one.
pub fn split_path(hit: &HitRow) -> (&str, &str) {
    let at = hit.name_start as usize;
    match (hit.path.get(..at), hit.path.get(at..)) {
        (Some(dir), Some(name)) if at > 0 && !name.is_empty() => {
            let dir = if dir.len() > 3 {
                dir.trim_end_matches('\\')
            } else {
                dir
            };
            (name, dir)
        }
        _ => (hit.path.as_str(), ""),
    }
}

/// Which results key, if any, a key press is. With the query box focused
/// only the keys that do not edit text reach the results; with the list
/// focused all of them do. Presses with Alt are never results keys.
pub fn route_key(key: EKey, m: Modifiers, query_focused: bool) -> Option<Key> {
    if m.alt {
        return None;
    }
    let both = match key {
        EKey::ArrowUp if !m.shift => Some(Key::Up),
        EKey::ArrowDown if !m.shift => Some(Key::Down),
        EKey::PageUp => Some(Key::PageUp),
        EKey::PageDown => Some(Key::PageDown),
        // Copying the paths as text is not a text-box key.
        EKey::C if m.command && m.shift => Some(Key::CtrlShiftC),
        EKey::Enter if m.command => Some(Key::CtrlEnter),
        EKey::Enter => Some(Key::Enter),
        EKey::Escape => Some(Key::Esc),
        _ => None,
    };
    if both.is_some() || query_focused {
        return both;
    }
    match key {
        EKey::ArrowUp => Some(Key::ShiftUp),
        EKey::ArrowDown => Some(Key::ShiftDown),
        EKey::Home => Some(Key::Home),
        EKey::End => Some(Key::End),
        EKey::Delete => Some(Key::Delete),
        EKey::A if m.command => Some(Key::CtrlA),
        EKey::C if m.command => Some(Key::CtrlC),
        _ => None,
    }
}

/// Takes this frame's results keys out of the input, so the query box
/// does not also act on them.
fn take_keys(ctx: &egui::Context, query_focused: bool, list_active: bool) -> Vec<Key> {
    let list = list_active && !query_focused;
    ctx.input_mut(|i| {
        let mut keys = Vec::new();
        i.events.retain(|e| match e {
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => match route_key(*key, *modifiers, !list) {
                Some(k) => {
                    keys.push(k);
                    false
                }
                None => true,
            },
            _ => true,
        });
        // The list's Ctrl+C copies files and Ctrl+Shift+C paths, never the
        // query box's text.
        if list || keys.contains(&Key::CtrlShiftC) {
            i.events.retain(|e| !matches!(e, egui::Event::Copy));
        }
        keys
    })
}

#[cfg(test)]
mod tests {
    use chrono::{Duration as Days, Local, TimeZone};

    use super::*;

    fn filetime(t: chrono::DateTime<Local>) -> i64 {
        t.timestamp() * 10_000_000 + FILETIME_UNIX_EPOCH
    }

    #[test]
    fn size_and_date_formatting_bm_en() {
        assert_eq!(format_size(Lang::Ms, 1536), "1,5 KB");
        assert_eq!(format_size(Lang::En, 1536), "1.5 KB");
        assert_eq!(format_size(Lang::Ms, 0), "0 B");
        assert_eq!(format_size(Lang::En, 1023), "1023 B");
        assert_eq!(format_size(Lang::En, 1024), "1 KB");
        assert_eq!(format_size(Lang::Ms, 48 * 1024 + 100), "48 KB");
        assert_eq!(format_size(Lang::Ms, 5 * 1024 * 1024 / 2), "2,5 MB");
        assert_eq!(format_size(Lang::En, 3 << 30), "3 GB");
        assert_eq!(format_size(Lang::En, 1_234 << 30), "1.2 TB");

        let now = Local.with_ymd_and_hms(2026, 12, 25, 15, 0, 0).unwrap();
        let two_days = filetime(now - Days::days(2));
        assert_eq!(format_modified(Lang::Ms, two_days, now), "2 hari");
        assert_eq!(format_modified(Lang::En, two_days, now), "2 days");
        let one_day = filetime(now - Days::days(1));
        assert_eq!(format_modified(Lang::En, one_day, now), "1 day");
        let minutes = filetime(now - Days::minutes(5));
        assert_eq!(format_modified(Lang::Ms, minutes, now), "5 minit");
        assert_eq!(format_modified(Lang::En, minutes, now), "5 min");
        let hours = filetime(now - Days::hours(3));
        assert_eq!(format_modified(Lang::Ms, hours, now), "3 jam");
        assert_eq!(format_modified(Lang::En, hours, now), "3 h");
        let seconds = filetime(now - Days::seconds(20));
        assert_eq!(format_modified(Lang::Ms, seconds, now), "baru sahaja");
        assert_eq!(format_modified(Lang::En, seconds, now), "just now");
        let dec = filetime(Local.with_ymd_and_hms(2026, 12, 12, 9, 30, 0).unwrap());
        assert_eq!(format_modified(Lang::Ms, dec, now), "12 Dis");
        assert_eq!(format_modified(Lang::En, dec, now), "12 Dec");
        let aug = filetime(Local.with_ymd_and_hms(2025, 8, 3, 9, 30, 0).unwrap());
        assert_eq!(format_modified(Lang::Ms, aug, now), "3 Ogo 2025");
        assert_eq!(format_modified(Lang::En, aug, now), "3 Aug 2025");
        // Unknown or in the future: the date, never a negative age.
        assert_eq!(format_modified(Lang::En, 0, now), "");
        let later = filetime(now + Days::days(1));
        assert_eq!(format_modified(Lang::En, later, now), "26 Dec");
    }
}

#[cfg(test)]
mod window_tests {
    use std::time::{Duration, Instant};

    use cari_ipc::proto::{HitRow, Request, Response};
    use eframe::egui::{self, Key as EKey, Modifiers, PointerButton, Pos2, Rect, vec2};

    use super::{Action, View, route_key, split_path};
    use crate::backend::{Event, LaunchProblem, Mode, Problem};
    use crate::state::{Banner, Command, DEBOUNCE, Key};
    use cari_core::i18n::{Lang, Msg, t};

    fn hit(i: usize) -> HitRow {
        HitRow {
            path: format!(r"C:\data\file{i}.txt"),
            name_start: 8,
            size: 1536,
            mtime: 0,
            ctime: 0,
            is_dir: false,
            stale: false,
        }
    }

    fn results(seq: u64, offset: u32, n: usize, total: u64, stale: bool) -> Response {
        Response::Results {
            seq,
            offset,
            next_offset: offset + n as u32,
            total,
            rows: (0..n).map(|i| hit(offset as usize + i)).collect(),
            suggestions: Vec::new(),
            elapsed_ms: 3,
            indexed: 10,
            stale,
        }
    }

    /// One frame of `view` at 800×600 with these input events.
    fn frame(
        ctx: &egui::Context,
        view: &mut View,
        events: Vec<egui::Event>,
        now: Instant,
    ) -> Vec<Action> {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
            events,
            ..Default::default()
        };
        let mut out = Vec::new();
        ctx.run_ui(input, |ui| out.extend(view.ui(ui, now)))
            .drop_without_applying_deltas();
        out
    }

    fn key(k: EKey, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn searches(actions: &[Action]) -> Vec<u64> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Backend(Request::Search(r)) => Some(r.seq),
                _ => None,
            })
            .collect()
    }

    /// A view showing `n` of `total` rows for the query "laporan".
    fn loaded(n: usize, total: u64) -> View {
        let mut view = View::new(Lang::En);
        let sent = view.search_now("laporan".into());
        assert_eq!(searches(&sent), vec![1]);
        assert!(
            view.on_event(Event::Response(results(1, 0, n, total, false)))
                .is_empty()
        );
        view
    }

    /// Clicks down the left edge of the table until a row is selected;
    /// returns where.
    fn click_a_row(ctx: &egui::Context, view: &mut View, now: Instant) -> Pos2 {
        for y in (30..300).step_by(6) {
            let pos = Pos2::new(60.0, y as f32);
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            frame(
                ctx,
                view,
                vec![egui::Event::PointerMoved(pos), press(true)],
                now,
            );
            frame(ctx, view, vec![press(false)], now);
            if !view.state.selected.is_empty() {
                return pos;
            }
        }
        panic!("no row could be clicked");
    }

    fn drags(actions: &[Action]) -> Vec<Vec<String>> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::DragOut(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    fn button(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn dragging_selected_rows_past_6px_drags_them_out() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        let mut view = loaded(5, 5);
        let pos = click_a_row(&ctx, &mut view, now);
        let selected = view.state.selected_paths();
        assert_eq!(selected.len(), 1);

        let mut out = frame(
            &ctx,
            &mut view,
            vec![egui::Event::PointerMoved(pos), button(pos, true)],
            now,
        );
        out.extend(frame(
            &ctx,
            &mut view,
            vec![egui::Event::PointerMoved(pos + vec2(4.0, 0.0))],
            now,
        ));
        assert!(drags(&out).is_empty(), "4 px is not a drag");
        let out = frame(
            &ctx,
            &mut view,
            vec![egui::Event::PointerMoved(pos + vec2(12.0, 0.0))],
            now,
        );
        assert_eq!(drags(&out), vec![selected.clone()]);
        // One drag per press, even while egui still thinks the button is
        // down (DoDragDrop took the release).
        let out = frame(
            &ctx,
            &mut view,
            vec![egui::Event::PointerMoved(pos + vec2(30.0, 0.0))],
            now,
        );
        assert!(drags(&out).is_empty());
        frame(
            &ctx,
            &mut view,
            vec![button(pos + vec2(30.0, 0.0), false)],
            now,
        );

        // Dragging a row that is not selected selects it and drags it alone.
        let other = pos + vec2(0.0, 40.0);
        frame(
            &ctx,
            &mut view,
            vec![egui::Event::PointerMoved(other), button(other, true)],
            now,
        );
        let out = frame(
            &ctx,
            &mut view,
            vec![egui::Event::PointerMoved(other + vec2(12.0, 0.0))],
            now,
        );
        let dragged = drags(&out);
        assert_eq!(dragged.len(), 1);
        assert_eq!(dragged[0], view.state.selected_paths());
        assert_ne!(dragged[0], selected);
    }

    #[test]
    fn a_drop_searches_again_and_a_cancel_does_not() {
        let ctx = egui::Context::default();
        let t0 = Instant::now();
        let mut view = loaded(5, 5);
        view.drag_ended(false, t0);
        let later = t0 + Duration::from_millis(1001);
        assert!(searches(&frame(&ctx, &mut view, vec![], later)).is_empty());
        view.drag_ended(true, later);
        let out = frame(&ctx, &mut view, vec![], later + Duration::from_millis(1001));
        assert_eq!(searches(&out), vec![2]);
    }

    static ICON_CALLS: std::sync::Mutex<Vec<(String, bool)>> = std::sync::Mutex::new(Vec::new());

    fn counting_icon(ext: &str, is_dir: bool) -> Option<(u32, u32, Vec<u8>)> {
        ICON_CALLS.lock().unwrap().push((ext.to_string(), is_dir));
        Some((2, 2, vec![255; 16]))
    }

    #[test]
    fn row_icons_come_from_the_shell_once_per_extension() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        let mut view = loaded(5, 5);
        view.set_icons(counting_icon);
        frame(&ctx, &mut view, vec![], now);
        frame(&ctx, &mut view, vec![], now);
        assert_eq!(
            *ICON_CALLS.lock().unwrap(),
            vec![("txt".to_string(), false)]
        );
    }

    #[test]
    fn extensions_for_icons() {
        use super::icon_ext;
        assert_eq!(icon_ext("Laporan.DOCX"), "docx");
        assert_eq!(icon_ext("README"), "");
        assert_eq!(icon_ext(".gitignore"), "gitignore");
        assert_eq!(icon_ext("a.tar.gz"), "gz");
        assert_eq!(icon_ext(&format!("x.{}", "e".repeat(40))), "");
    }

    #[test]
    fn keys_go_to_the_query_box_while_it_has_focus() {
        let none = Modifiers::NONE;
        let ctrl = Modifiers::COMMAND;
        let shift = Modifiers::SHIFT;
        // The query box keeps its editing keys.
        for (k, m) in [
            (EKey::Delete, none),
            (EKey::A, ctrl),
            (EKey::Home, none),
            (EKey::End, none),
            (EKey::ArrowDown, shift),
            (EKey::ArrowUp, shift),
            (EKey::C, ctrl),
        ] {
            assert_eq!(route_key(k, m, true), None, "{k:?} {m:?}");
        }
        // The list takes them once it has focus.
        assert_eq!(route_key(EKey::Delete, none, false), Some(Key::Delete));
        assert_eq!(route_key(EKey::A, ctrl, false), Some(Key::CtrlA));
        assert_eq!(route_key(EKey::Home, none, false), Some(Key::Home));
        assert_eq!(route_key(EKey::End, none, false), Some(Key::End));
        assert_eq!(
            route_key(EKey::ArrowDown, shift, false),
            Some(Key::ShiftDown)
        );
        assert_eq!(route_key(EKey::ArrowUp, shift, false), Some(Key::ShiftUp));
        assert_eq!(route_key(EKey::C, ctrl, false), Some(Key::CtrlC));
        assert_eq!(
            route_key(EKey::C, ctrl | shift, false),
            Some(Key::CtrlShiftC)
        );
        // Moving, opening and hiding work from both.
        for focused in [true, false] {
            assert_eq!(route_key(EKey::ArrowDown, none, focused), Some(Key::Down));
            assert_eq!(route_key(EKey::ArrowUp, none, focused), Some(Key::Up));
            assert_eq!(
                route_key(EKey::PageDown, none, focused),
                Some(Key::PageDown)
            );
            assert_eq!(route_key(EKey::PageUp, none, focused), Some(Key::PageUp));
            assert_eq!(route_key(EKey::Enter, none, focused), Some(Key::Enter));
            assert_eq!(route_key(EKey::Enter, ctrl, focused), Some(Key::CtrlEnter));
            assert_eq!(route_key(EKey::Escape, none, focused), Some(Key::Esc));
            assert_eq!(
                route_key(EKey::C, ctrl | shift, focused),
                Some(Key::CtrlShiftC)
            );
            assert_eq!(route_key(EKey::Enter, Modifiers::ALT, focused), None);
            assert_eq!(route_key(EKey::X, none, focused), None);
        }
    }

    #[test]
    fn delete_recycles_only_when_the_list_has_focus() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        let mut view = loaded(50, 50);
        frame(&ctx, &mut view, vec![], now);
        // The query box has focus: Delete edits the text.
        view.state.selected.insert(0);
        let out = frame(
            &ctx,
            &mut view,
            vec![key(EKey::Delete, Modifiers::NONE)],
            now,
        );
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Shell(Command::Recycle(_)))),
            "{out:?}"
        );

        view.state.selected.clear();
        click_a_row(&ctx, &mut view, now);
        let row = *view.state.selected.first().unwrap();
        let out = frame(
            &ctx,
            &mut view,
            vec![key(EKey::Delete, Modifiers::NONE)],
            now,
        );
        let path = view.state.rows[row].path.clone();
        assert!(
            out.contains(&Action::Shell(Command::Recycle(vec![path]))),
            "{out:?}"
        );
    }

    #[test]
    fn only_the_rows_in_view_are_laid_out_and_pages_follow_the_scroll() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        let mut view = loaded(1000, 5000);
        let out = frame(&ctx, &mut view, vec![], now);
        assert!(out.is_empty(), "{out:?}");
        assert!(
            view.state.page_rows < 100,
            "{} rows laid out",
            view.state.page_rows
        );

        click_a_row(&ctx, &mut view, now);
        let mut out = frame(&ctx, &mut view, vec![key(EKey::End, Modifiers::NONE)], now);
        out.extend(frame(&ctx, &mut view, vec![], now));
        assert_eq!(view.state.cursor(), Some(999));
        let page = Action::Backend(Request::Page {
            seq: 1,
            offset: 1000,
            count: crate::state::PAGE,
        });
        assert_eq!(out.iter().filter(|a| **a == page).count(), 1, "{out:?}");
    }

    #[test]
    fn typing_searches_after_the_debounce() {
        let ctx = egui::Context::default();
        let t0 = Instant::now();
        let mut view = View::new(Lang::Ms);
        frame(&ctx, &mut view, vec![], t0);
        let out = frame(&ctx, &mut view, vec![egui::Event::Text("lap".into())], t0);
        assert!(searches(&out).is_empty());
        assert_eq!(view.state.query, "lap");
        let out = frame(&ctx, &mut view, vec![], t0 + DEBOUNCE);
        assert_eq!(searches(&out), vec![1]);
    }

    #[test]
    fn a_lost_indexer_shows_a_banner_and_the_new_backend_searches_again() {
        let mut view = loaded(10, 10);
        assert_eq!(view.mode(), None);
        assert!(view.on_event(Event::Lost).is_empty());
        assert_eq!(view.state.banner, Some(Banner::IndexerLost));
        let out = view.on_event(Event::Ready {
            mode: Mode::Local,
            restart: true,
        });
        assert_eq!(searches(&out), vec![2]);
        assert_eq!(view.state.banner, Some(Banner::SlowMode));
        assert_eq!(view.mode(), Some(Mode::Local));
        // A first connection has nothing to send again.
        let out = view.on_event(Event::Ready {
            mode: Mode::Fast,
            restart: false,
        });
        assert!(out.is_empty());
        assert_eq!(view.state.banner, None);
        // An indexer that is not elevated is slow mode too (spec §7.3).
        view.on_event(Event::Ready {
            mode: Mode::Slow,
            restart: false,
        });
        assert_eq!(view.state.banner, Some(Banner::SlowMode));
    }

    #[test]
    fn a_launch_disables_the_button_until_it_ends() {
        let mut view = loaded(1, 1);
        view.on_event(Event::Ready {
            mode: Mode::Local,
            restart: false,
        });
        assert!(!view.launching());
        view.on_event(Event::Launching);
        assert!(view.launching());
        view.on_event(Event::LaunchFailed(LaunchProblem::Refused));
        assert!(!view.launching());
        assert_eq!(view.notice(), Some(t(Lang::En, Msg::UiLaunchRefused)));
        view.on_event(Event::Launching);
        view.on_event(Event::Ready {
            mode: Mode::Fast,
            restart: true,
        });
        assert!(!view.launching());
    }

    #[test]
    fn the_update_notice_ends_the_status_line_until_hidden() {
        let mut view = View::new(Lang::En);
        assert_eq!(view.status_text(), t(Lang::En, Msg::UiLoading));
        view.set_update_notice("Updated to 1.2.0".into());
        assert_eq!(
            view.status_text(),
            format!("{} · Updated to 1.2.0", t(Lang::En, Msg::UiLoading))
        );
        view.clear_update_notice();
        assert_eq!(view.status_text(), t(Lang::En, Msg::UiLoading));
    }

    #[test]
    fn a_capped_open_is_a_notice_not_a_failure() {
        let mut view = View::new(Lang::En);
        view.opened_some(16, 40);
        assert_eq!(view.notice(), Some("Opened 16 of 40 files"));
        let mut view = View::new(Lang::Ms);
        view.opened_some(16, 40);
        assert_eq!(view.notice(), Some("16 daripada 40 fail dibuka"));
    }

    #[test]
    fn backend_problems_become_notices() {
        let mut view = View::new(Lang::En);
        view.on_event(Event::Problem(Problem::PipeTaken));
        assert_eq!(view.notice(), Some(t(Lang::En, Msg::UiPipeTaken)));
        view.on_event(Event::Problem(Problem::LocalLoadFailed("x".into())));
        assert_eq!(view.notice(), Some("The index could not be loaded: x"));
        view.on_event(Event::Problem(Problem::OldIndexer { stopped: true }));
        assert_eq!(view.notice(), Some(t(Lang::En, Msg::UiOldIndexerStopped)));
        view.on_event(Event::Problem(Problem::OldIndexer { stopped: false }));
        assert_eq!(view.notice(), Some(t(Lang::En, Msg::UiOldIndexerRunning)));
        view.on_event(Event::Problem(Problem::SearchTooSlow));
        assert_eq!(view.notice(), Some(t(Lang::En, Msg::UiSearchTooSlow)));
    }

    #[test]
    fn an_indexer_that_exits_at_once_says_why() {
        let mut view = View::new(Lang::En);
        view.on_event(Event::LaunchFailed(LaunchProblem::Exited {
            code: 3,
            reason: Some("cannot create the pipe".into()),
        }));
        assert_eq!(
            view.notice(),
            Some("The indexer stopped as soon as it started (code 3): cannot create the pipe")
        );
        view.on_event(Event::LaunchFailed(LaunchProblem::Exited {
            code: 101,
            reason: None,
        }));
        assert!(view.notice().unwrap().contains("(code 101)"));
    }

    #[test]
    fn a_stale_first_page_asks_for_the_volumes_status() {
        let mut view = View::new(Lang::En);
        view.search_now("x".into());
        assert!(!view.state.results_shown());
        let out = view.on_event(Event::Response(results(1, 0, 3, 3, true)));
        assert_eq!(out, vec![Action::Backend(Request::Status)]);
        assert!(view.state.results_shown());
    }

    #[test]
    fn the_results_are_searched_again_after_a_recycle() {
        let ctx = egui::Context::default();
        let t0 = Instant::now();
        let mut view = loaded(5, 5);
        view.refresh_soon(t0);
        assert!(searches(&frame(&ctx, &mut view, vec![], t0)).is_empty());
        let out = frame(&ctx, &mut view, vec![], t0 + Duration::from_millis(1001));
        assert_eq!(searches(&out), vec![2]);
    }

    #[test]
    fn names_and_folders_are_split_at_name_start() {
        assert_eq!(split_path(&hit(3)), ("file3.txt", r"C:\data"));
        let root = HitRow {
            path: r"C:\a.txt".into(),
            name_start: 3,
            ..hit(0)
        };
        assert_eq!(split_path(&root), ("a.txt", r"C:\"));
        let odd = HitRow {
            name_start: 999,
            ..hit(0)
        };
        assert_eq!(split_path(&odd), (odd.path.as_str(), ""));
    }
}
