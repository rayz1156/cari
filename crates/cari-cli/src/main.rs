//! `cari.exe`: with no arguments, the search window; with `--indexer`, the
//! indexer (see `indexer.rs`); with a subcommand, search every volume, show
//! the index status, or rebuild it.
//!
//! Exit codes: 0 = results (or the command succeeded), 1 = no results,
//! 2 = error. A volume that fails to load is reported on stderr but is not an
//! error while at least one volume loaded.

#[cfg(windows)]
use clap::{Parser, Subcommand, ValueEnum};

/// Cari: carian fail pantas / fast file search.
#[cfg(windows)]
#[derive(Parser)]
#[command(name = "cari", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[cfg(windows)]
#[derive(Subcommand)]
enum Command {
    /// Cari fail dan folder / Search files and folders.
    #[command(visible_alias = "search")]
    Cari(SearchArgs),
    /// Keadaan indeks setiap volum / Index status of each volume.
    Status,
    /// Bina semula indeks setiap volum / Rebuild every volume's index.
    #[command(name = "indeks-semula", visible_alias = "reindex")]
    IndeksSemula,
}

#[cfg(windows)]
#[derive(clap::Args)]
struct SearchArgs {
    /// Pertanyaan; perkataan dicantum dengan ruang / Query; words are joined with spaces.
    #[arg(required = true, value_name = "QUERY")]
    query: Vec<String>,
    /// Bilangan hasil paling banyak, 0 = semua / Maximum results, 0 = all.
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Satu objek JSON setiap baris / One JSON object per line.
    #[arg(long)]
    json: bool,
    /// Susunan / Sort order.
    #[arg(long, value_enum, default_value_t = Sort::Name)]
    sort: Sort,
    /// Susunan menurun / Descending order.
    #[arg(long)]
    desc: bool,
    /// Tunjuk juga folder peribadi pengguna lain / Also show other users' private folders.
    #[arg(long = "semua", visible_alias = "all")]
    all: bool,
    /// Tunjuk juga fail sistem / Also show system files.
    #[arg(long = "sistem", visible_alias = "system")]
    system: bool,
}

#[cfg(windows)]
#[derive(Clone, Copy, ValueEnum)]
enum Sort {
    Name,
    Path,
    Size,
    Modified,
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, _) => return ui(cari_win::ui_lang()),
        (Some(a), None) if a == "--indexer" => {
            let code = cari_cli::indexer::run_indexer();
            return std::process::ExitCode::from(u8::try_from(code).unwrap_or(app::ERROR));
        }
        _ => {}
    }
    // SAFETY: no thread has been started yet.
    for name in unsafe { cari_cli::hooks::drop_test_hooks(cari_win::is_elevated()) } {
        eprintln!("cari: {name} ignored (elevated) / {name} diabaikan (dinaikkan)");
    }
    let lang = cari_win::ui_lang();
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Cari(args) => app::search(lang, &args),
        Command::Status => app::status(lang, false),
        Command::IndeksSemula => app::status(lang, true),
    };
    std::process::ExitCode::from(code)
}

/// The search window. A double-clicked `cari.exe` owns a console of its own;
/// that console is closed so no empty console window stays open. Started
/// from a terminal, the terminal keeps its console.
#[cfg(windows)]
fn ui(lang: cari_core::i18n::Lang) -> std::process::ExitCode {
    // Failing to detach only leaves a console window open.
    let _ = console::detach_if_sole_process();
    match cari_ui::run_ui(cari_ui::UiOptions { lang }) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cari: {e}");
            std::process::ExitCode::from(app::ERROR)
        }
    }
}

#[cfg(windows)]
mod console {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

    /// Detaches from the console when this process is the only one attached
    /// to it. `Ok(true)` when it detached, `Ok(false)` when there is no
    /// console or other processes share it.
    pub fn detach_if_sole_process() -> std::io::Result<bool> {
        let mut pids = [0u32; 2];
        // SAFETY: `pids` holds `pids.len()` u32 values.
        let n = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
        if n != 1 {
            return Ok(false);
        }
        // SAFETY: no arguments; only detaches this process from its console.
        if unsafe { FreeConsole() } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(true)
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("cari runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
mod app {
    use std::time::{Instant, SystemTime};

    use cari_cli::output::{self, Out, err_line, msg};
    use cari_core::VolumeIndex;
    use cari_core::fuzzy::{suggest, suggestion_term};
    use cari_core::i18n::{Lang, Msg, t};
    use cari_core::privacy::hidden_subtrees;
    use cari_core::query;
    use cari_core::search::{SearchOptions, SortKey, search as run_search};
    use cari_engine::load::{LoadedVolume, load_all_at};
    use cari_engine::paths;
    use fixedbitset::FixedBitSet;
    use rayon::prelude::*;

    use super::{SearchArgs, Sort};

    pub const HITS: u8 = 0;
    pub const NO_HITS: u8 = 1;
    pub const ERROR: u8 = 2;

    /// Most "did you mean" names shown.
    const MAX_SUGGESTIONS: usize = 5;

    /// `cari cari`. The query is parsed before loading, so a mistake in it
    /// is reported at once.
    pub fn search(lang: Lang, args: &SearchArgs) -> u8 {
        let text = args.query.join(" ");
        let q = match query::parse(&text, chrono::Local::now()) {
            Ok(q) => q,
            Err(e) => {
                err_line(&e.message(lang));
                return ERROR;
            }
        };
        let Some(volumes) = load(lang, false) else {
            return ERROR;
        };
        let hidden = if args.all {
            Vec::new()
        } else {
            hidden_sets(lang, &volumes)
        };
        let hidden_refs: Vec<Option<&FixedBitSet>> = hidden.iter().map(Some).collect();
        let indexes: Vec<&VolumeIndex> = volumes.iter().map(|v| &v.index).collect();
        let opts = SearchOptions {
            limit: if args.limit == 0 {
                usize::MAX
            } else {
                args.limit
            },
            sort: match args.sort {
                Sort::Name => SortKey::Name,
                Sort::Path => SortKey::Path,
                Sort::Size => SortKey::Size,
                Sort::Modified => SortKey::Modified,
            },
            descending: args.desc,
            show_system: args.system,
            hidden: hidden_refs.clone(),
            cancel: None,
        };
        let started = Instant::now();
        let result = run_search(&indexes, &q, &opts);
        let took = started.elapsed();

        let mut out = Out::new(std::io::stdout().lock());
        let written = result
            .hits
            .iter()
            .try_for_each(|h| {
                let v = &volumes[usize::from(h.vol)];
                let line = if args.json {
                    output::json_hit(&v.index, h.idx, v.stale)
                } else {
                    v.index.full_path(h.idx)
                };
                out.line(&line)
            })
            .and_then(|()| out.flush());
        if let Err(e) = written {
            err_line(&msg(lang, Msg::ErrOutput, &[("detail", &e.to_string())]));
            return ERROR;
        }

        if !args.json {
            let stale = volumes.iter().any(|v| v.stale);
            err_line(&output::summary(
                lang,
                result.hits.len(),
                result.total,
                took,
                stale,
            ));
            if result.total == 0
                && let Some(term) = suggestion_term(&q)
            {
                let names = suggest(&indexes, &term, MAX_SUGGESTIONS, &hidden_refs, args.system);
                for line in output::suggestions(lang, &names) {
                    err_line(&line);
                }
            }
        }
        if result.total > 0 { HITS } else { NO_HITS }
    }

    /// `status`, or `indeks-semula` when `rescan`: one line per volume.
    pub fn status(lang: Lang, rescan: bool) -> u8 {
        let Some(volumes) = load(lang, rescan) else {
            return ERROR;
        };
        let dir = paths::data_dir().ok();
        let mut out = Out::new(std::io::stdout().lock());
        let written = volumes
            .iter()
            .try_for_each(|v| {
                let age = dir.as_deref().and_then(|d| {
                    let file = paths::index_path_in(d, v.index.info().serial);
                    let modified = std::fs::metadata(file).and_then(|m| m.modified()).ok()?;
                    Some(
                        SystemTime::now()
                            .duration_since(modified)
                            .unwrap_or_default(),
                    )
                });
                out.line(&output::status_line(lang, v, age))
            })
            .and_then(|()| out.flush());
        if let Err(e) = written {
            err_line(&msg(lang, Msg::ErrOutput, &[("detail", &e.to_string())]));
            return ERROR;
        }
        HITS
    }

    /// Loads every volume and reports problems on stderr. `None` (after an
    /// error message) when no volume loaded.
    fn load(lang: Lang, rescan: bool) -> Option<Vec<LoadedVolume>> {
        // The settings' exclusions apply here too. An unusable settings
        // file means the defaults; the indexer logs why.
        let dir = match paths::data_dir() {
            Ok(dir) => dir,
            Err(e) => {
                err_line(&format!("cari: {e}"));
                return None;
            }
        };
        let _ = cari_engine::load::apply_settings(&dir);
        // Elevated, the index files are the protected ones the elevated
        // indexer uses; the folder is held while they are written.
        let protected = if cari_win::is_elevated() {
            let sid = cari_win::current_user_sid().unwrap_or_default();
            match cari_cli::hooks::protected_dir(&dir, &sid) {
                Ok(p) => Some(p),
                Err(e) => {
                    err_line(&format!(
                        "cari: {}",
                        cari_cli::hooks::protected_dir_problem(&dir, &e)
                    ));
                    return None;
                }
            }
        } else {
            None
        };
        let index_dir = protected.as_ref().map_or(dir.as_path(), |p| p.path());
        let never = std::sync::atomic::AtomicBool::new(false);
        let (volumes, errors) = load_all_at(index_dir, rescan, &never, true);
        drop(protected);
        for line in output::load_problems(lang, &volumes, &errors) {
            err_line(&line);
        }
        if volumes.is_empty() {
            err_line(t(lang, Msg::ErrNoVolumes));
            return None;
        }
        Some(volumes)
    }

    /// The default privacy filter: one hidden set per volume, in order, built
    /// from the loaded (caught-up) indexes.
    ///
    /// When the current account is unknown, the filter is built for no
    /// account, which hides every user's folders. When the registry's
    /// profile list could only be read in part, a profile kept outside a
    /// `Users` folder may escape the filter; a warning says so. Folders that
    /// cannot be listed are already hidden whole by `default_hidden_prefixes`.
    fn hidden_sets(lang: Lang, volumes: &[LoadedVolume]) -> Vec<FixedBitSet> {
        let sid = cari_win::current_user_sid().unwrap_or_else(|_| {
            err_line(t(lang, Msg::WarnUnknownUser));
            String::new()
        });
        let built: Vec<(FixedBitSet, bool)> = volumes
            .par_iter()
            .map(|v| {
                let p = cari_engine::privacy::default_paths(&v.index.info().root, &sid);
                (hidden_subtrees(&v.index, &p.hide, &p.allow), p.incomplete)
            })
            .collect();
        if built.iter().any(|(_, incomplete)| *incomplete) {
            err_line(t(lang, Msg::WarnProfilesIncomplete));
        }
        built.into_iter().map(|(set, _)| set).collect()
    }
}
