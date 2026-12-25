//! `cari.exe`: with no arguments, the search window; with `--indexer`, the
//! indexer (see `indexer.rs`); with a subcommand, search every volume, show
//! the index status, or rebuild it.
//!
//! The commands ask the running indexer first (`remote.rs`). When none
//! answers, or it stops answering, they load the volumes here as Plan 1
//! did; they never start an indexer (no UAC, spec §7.11-3). Both ways print
//! the same lines, NDJSON, summary and exit codes; only `status` says which
//! was used, on its first line.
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
    /// Hentikan pengindeks (indeks disimpan dahulu) / Stop the indexer (it saves first).
    #[command(visible_alias = "stop")]
    Henti,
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
            // Started by the window through UAC the indexer has a console
            // of its own (hidden by SW_HIDE); let go of it so no console
            // window can show. From a terminal the terminal keeps it.
            let _ = console::detach_if_sole_process();
            let code = cari_cli::indexer::run_indexer();
            return std::process::ExitCode::from(u8::try_from(code).unwrap_or(app::ERROR));
        }
        _ => {}
    }
    // SAFETY: no thread has been started yet.
    for name in unsafe { cari_cli::hooks::drop_test_hooks(cari_win::is_elevated()) } {
        eprintln!("cari: {name} ignored (elevated) / {name} diabaikan (dinaikkan)");
    }
    let lang = cli_lang();
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Cari(args) => app::search(lang, &args),
        Command::Status => app::status(lang, false),
        Command::IndeksSemula => app::status(lang, true),
        Command::Henti => app::stop(lang),
    };
    std::process::ExitCode::from(code)
}

/// The command line's language: the settings' when they name one (as the
/// window does), else Windows'.
#[cfg(windows)]
fn cli_lang() -> cari_core::i18n::Lang {
    let os = cari_win::ui_lang();
    match cari_engine::paths::data_dir() {
        Ok(dir) => cari_ui::lang_of(&cari_engine::settings::Settings::load(&dir).0, os),
        Err(_) => os,
    }
}

/// The search window. A double-clicked `cari.exe` owns a console of its own;
/// that console is closed so no empty console window stays open. Started
/// from a terminal, the terminal keeps its console.
#[cfg(windows)]
fn ui(lang: cari_core::i18n::Lang) -> std::process::ExitCode {
    // SAFETY: no thread has been started yet.
    let dropped = unsafe { cari_cli::hooks::drop_test_hooks(cari_win::is_elevated()) };
    // Failing to detach only leaves a console window open.
    let detached = console::detach_if_sole_process().unwrap_or(false);
    if !detached {
        for name in dropped {
            eprintln!("cari: {name} ignored (elevated) / {name} diabaikan (dinaikkan)");
        }
    }
    match cari_ui::run_ui(cari_ui::UiOptions { lang }) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            let text = format!("cari: {e}");
            if detached {
                // No console left to print to.
                cari_ui::error_box(&text);
            } else {
                eprintln!("{text}");
            }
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
    use std::time::{Duration, Instant, SystemTime};

    use cari_cli::output::{self, Offer, Out, Printed, err_line, msg, warning_line};
    use cari_cli::remote::{Failure, Remote};
    use cari_core::VolumeIndex;
    use cari_core::fuzzy::{suggest, suggestion_term};
    use cari_core::i18n::{Lang, Msg, t};
    use cari_core::privacy::hidden_subtrees;
    use cari_core::query::{self, Query};
    use cari_core::search::{SearchOptions, SortKey, search as run_search};
    use cari_engine::load::{self, LoadWarning, LoadedVolume};
    use cari_engine::paths;
    use cari_ipc::proto::{SearchReq, VolumeStatus};
    use fixedbitset::FixedBitSet;
    use rayon::prelude::*;

    use super::{SearchArgs, Sort};

    pub const HITS: u8 = 0;
    pub const NO_HITS: u8 = 1;
    pub const ERROR: u8 = 2;

    /// Most "did you mean" names shown.
    const MAX_SUGGESTIONS: usize = 5;
    /// Longest wait for a stopping indexer. Saving a large index can take
    /// seconds, and a reindex running when `Shutdown` came is cancelled and
    /// joined before the live volumes are saved: a volume part way through
    /// its `$MFT` read or walk notices the cancel only at its next check.
    /// The status answer does not say whether a reindex runs, so the wait
    /// is long enough for both every time.
    const STOP_WAIT: Duration = Duration::from_secs(60);

    type StdoutOut = Out<std::io::StdoutLock<'static>>;

    /// `cari cari`. The query is parsed first, so a mistake in it is
    /// reported at once. Then the indexer is asked; if it is not running,
    /// is another version, or stops answering part way, the volumes are
    /// loaded here and the rows already printed (matched by path) are not
    /// printed again.
    pub fn search(lang: Lang, args: &SearchArgs) -> u8 {
        let text = args.query.join(" ");
        let q = match query::parse(&text, chrono::Local::now()) {
            Ok(q) => q,
            Err(e) => {
                err_line(&e.message(lang));
                return ERROR;
            }
        };
        let mut out = Out::new(std::io::stdout().lock());
        let failure = match Remote::connect() {
            Ok(mut remote) => {
                let mut printed = Printed::new(args.limit, true);
                match search_remote(lang, args, &text, &mut remote, &mut out, &mut printed) {
                    Ok(code) => return code,
                    Err(f @ Failure::Indexer(_)) => {
                        printed.stop_tracking();
                        return fallback(lang, args, &q, &mut out, printed, f);
                    }
                    Err(f) => f,
                }
            }
            Err(f) => f,
        };
        fallback(
            lang,
            args,
            &q,
            &mut out,
            Printed::new(args.limit, false),
            failure,
        )
    }

    /// What to do when the indexer could not answer the whole search.
    fn fallback(
        lang: Lang,
        args: &SearchArgs,
        q: &Query,
        out: &mut StdoutOut,
        printed: Printed,
        failure: Failure,
    ) -> u8 {
        match failure {
            Failure::Indexer(_) => search_local(lang, args, q, out, printed),
            Failure::OldIndexer => {
                err_line(t(lang, Msg::WarnOldIndexer));
                search_local(lang, args, q, out, printed)
            }
            Failure::Server(m) => {
                let _ = out.flush();
                err_line(&m);
                ERROR
            }
            Failure::Output(e) => output_error(lang, &e),
        }
    }

    fn output_error(lang: Lang, e: &std::io::Error) -> u8 {
        err_line(&msg(lang, Msg::ErrOutput, &[("detail", &e.to_string())]));
        ERROR
    }

    fn sort_key(s: Sort) -> SortKey {
        match s {
            Sort::Name => SortKey::Name,
            Sort::Path => SortKey::Path,
            Sort::Size => SortKey::Size,
            Sort::Modified => SortKey::Modified,
        }
    }

    /// `cari cari` answered by the indexer. `printed` holds the rows
    /// printed, also when this fails.
    fn search_remote(
        lang: Lang,
        args: &SearchArgs,
        text: &str,
        remote: &mut Remote,
        out: &mut StdoutOut,
        printed: &mut Printed,
    ) -> Result<u8, Failure> {
        let req = SearchReq {
            seq: 0,
            query: text.to_string(),
            page: 0,
            sort: sort_key(args.sort),
            descending: args.desc,
            show_all: args.all,
            show_system: args.system,
            lang,
        };
        let found = remote.search(req, args.limit, &mut |row| {
            match printed.offer(&row.path) {
                Offer::Print => {}
                Offer::Skip => return Ok(true),
                Offer::Full => return Ok(false),
            }
            let line = if args.json {
                output::json_row(row)
            } else {
                row.path.clone()
            };
            out.line(&line)?;
            Ok(!out.is_closed() && !printed.is_full())
        })?;
        out.flush().map_err(Failure::Output)?;
        let total = usize::try_from(found.total).unwrap_or(usize::MAX);
        if !args.json {
            // Which volumes are stale, only when some is. If the indexer
            // cannot say, the note stays, without names.
            let stale_roots: Vec<String> = if found.stale {
                remote
                    .status()
                    .map(|vols| {
                        vols.into_iter()
                            .filter(|v| v.stale)
                            .map(|v| v.root)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let took = Duration::from_millis(u64::from(found.elapsed_ms));
            err_line(&output::summary(
                lang,
                printed.count(),
                total,
                took,
                found.stale,
                &stale_roots,
            ));
            if total == 0 {
                for line in output::suggestions(lang, &found.suggestions) {
                    err_line(&line);
                }
            }
        }
        Ok(if total > 0 { HITS } else { NO_HITS })
    }

    /// `cari cari` over volumes loaded here. `printed` holds the rows the
    /// indexer printed before it stopped answering; they are not printed
    /// again.
    fn search_local(
        lang: Lang,
        args: &SearchArgs,
        q: &Query,
        out: &mut StdoutOut,
        mut printed: Printed,
    ) -> u8 {
        let Some(volumes) = load_here(lang, false) else {
            let _ = out.flush();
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
            // Rows already printed may come again and are skipped.
            limit: if args.limit == 0 {
                usize::MAX
            } else {
                args.limit.saturating_add(printed.count())
            },
            sort: sort_key(args.sort),
            descending: args.desc,
            show_system: args.system,
            hidden: hidden_refs.clone(),
            cancel: None,
        };
        let started = Instant::now();
        let result = run_search(&indexes, q, &opts);
        let took = started.elapsed();

        let written = result
            .hits
            .iter()
            .try_for_each(|h| {
                let v = &volumes[usize::from(h.vol)];
                let path = v.index.full_path(h.idx);
                match printed.offer(&path) {
                    Offer::Print => {}
                    Offer::Skip => return Ok(()),
                    Offer::Full => return Err(None),
                }
                let line = if args.json {
                    output::json_hit_at(&v.index, h.idx, &path, v.stale)
                } else {
                    path
                };
                out.line(&line).map_err(Some)
            })
            .or_else(|e| e.map_or(Ok(()), Err))
            .and_then(|()| out.flush());
        if let Err(e) = written {
            return output_error(lang, &e);
        }

        if !args.json {
            let stale_roots: Vec<String> = volumes
                .iter()
                .filter(|v| v.stale)
                .map(|v| v.index.info().root.clone())
                .collect();
            err_line(&output::summary(
                lang,
                printed.count(),
                result.total,
                took,
                !stale_roots.is_empty(),
                &stale_roots,
            ));
            if result.total == 0
                && let Some(term) = suggestion_term(q)
            {
                let names = suggest(&indexes, &term, MAX_SUGGESTIONS, &hidden_refs, args.system);
                for line in output::suggestions(lang, &names) {
                    err_line(&line);
                }
            }
        }
        if result.total > 0 { HITS } else { NO_HITS }
    }

    /// `status`, or `indeks-semula` when `rescan`: whether the indexer
    /// runs, then one line per volume.
    pub fn status(lang: Lang, rescan: bool) -> u8 {
        let failure = match Remote::connect() {
            Ok(mut remote) => match status_remote(lang, rescan, &mut remote) {
                Ok(code) => return code,
                Err(f) => f,
            },
            Err(f) => f,
        };
        match failure {
            Failure::Indexer(_) => status_local(lang, rescan),
            Failure::OldIndexer => {
                err_line(t(lang, Msg::WarnOldIndexer));
                status_local(lang, rescan)
            }
            Failure::Server(m) => {
                err_line(&m);
                ERROR
            }
            Failure::Output(e) => output_error(lang, &e),
        }
    }

    /// `henti`: asks the running indexer to stop, then waits until its pipe
    /// is gone, which it drops only after saving its indexes, just before
    /// it exits. Exit 0 once stopped, 1 when no indexer runs, 2 when it
    /// refused or is still running after [`STOP_WAIT`].
    pub fn stop(lang: Lang) -> u8 {
        let name = match cari_win::current_user_sid() {
            Ok(sid) => cari_ipc::pipe::indexer_pipe_name(&sid),
            Err(e) => {
                err_line(&format!("cari: {e}"));
                return ERROR;
            }
        };
        stop_connected(lang, connect_for_stop(&name, BUSY_WAIT), &name)
    }

    /// How long `henti` keeps trying a pipe whose every instance is taken.
    const BUSY_WAIT: Duration = Duration::from_secs(10);

    /// Connects to the indexer on pipe `name` for `henti`. While the pipe
    /// exists but every instance is taken (the indexer serving its limit of
    /// clients), it tries again for up to `busy_wait`: busy is not gone.
    fn connect_for_stop(name: &str, busy_wait: Duration) -> Result<Remote, Failure> {
        use cari_cli::remote::{CONNECT_TIMEOUT, HELLO_TIMEOUT, REPLY_TIMEOUT};
        let started = Instant::now();
        loop {
            match cari_ipc::pipe::PipeClient::connect(name, CONNECT_TIMEOUT) {
                Ok(conn) => return Remote::handshake(conn, HELLO_TIMEOUT, REPLY_TIMEOUT),
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        && started.elapsed() < busy_wait =>
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(Failure::Indexer(e)),
            }
        }
    }

    /// The rest of `henti`, once connecting to the indexer on pipe `name`
    /// gave `connected`.
    fn stop_connected(lang: Lang, connected: Result<Remote, Failure>, name: &str) -> u8 {
        let mut remote = match connected {
            Ok(remote) => remote,
            // The pipe belongs to a program that is not Cari's indexer.
            Err(Failure::Indexer(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                err_line(&format!("cari: {e}"));
                return ERROR;
            }
            // Still busy after the wait: it runs, but would not take us.
            Err(Failure::Indexer(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                err_line(&msg(
                    lang,
                    Msg::IndexerStopBusy,
                    &[("secs", &BUSY_WAIT.as_secs().to_string())],
                ));
                return ERROR;
            }
            Err(Failure::Indexer(_)) => {
                err_line(t(lang, Msg::IndexerStopNotRunning));
                return NO_HITS;
            }
            // Another version: the frozen Shutdown, sent without a Hello,
            // stops any indexer of this version or a later one.
            Err(Failure::OldIndexer) => {
                return match stop_other_version(name) {
                    Ok(()) => wait_until_stopped(lang, name),
                    Err(e) => {
                        err_line(t(lang, Msg::WarnOldIndexer));
                        err_line(&format!("cari: {e}"));
                        ERROR
                    }
                };
            }
            Err(Failure::Server(m)) => {
                err_line(&m);
                return ERROR;
            }
            Err(Failure::Output(e)) => return output_error(lang, &e),
        };
        match remote.shutdown() {
            Ok(()) => {}
            Err(Failure::Server(m)) => {
                err_line(&m);
                return ERROR;
            }
            // The answer did not come: the indexer may or may not stop.
            Err(Failure::Indexer(e) | Failure::Output(e)) => {
                err_line(&format!("cari: {e}"));
                return ERROR;
            }
            Err(Failure::OldIndexer) => {
                err_line(t(lang, Msg::WarnOldIndexer));
                return ERROR;
            }
        }
        drop(remote);
        wait_until_stopped(lang, name)
    }

    /// Asks the indexer on pipe `name`, whose `Hello` did not match, to stop
    /// (`Shutdown` as the first message).
    fn stop_other_version(name: &str) -> std::io::Result<()> {
        let conn = cari_ipc::pipe::PipeClient::connect(name, cari_cli::remote::CONNECT_TIMEOUT)?;
        cari_ipc::client::shutdown_first(conn, cari_cli::remote::REPLY_TIMEOUT)
    }

    /// The end of `henti` once the indexer agreed to stop: waits until its
    /// pipe is gone (it drops it only after saving, just before it exits).
    fn wait_until_stopped(lang: Lang, name: &str) -> u8 {
        let started = Instant::now();
        loop {
            match cari_ipc::pipe::pipe_exists(name) {
                Ok(false) => break,
                Ok(true) => {}
                Err(e) => {
                    err_line(&format!("cari: {e}"));
                    return ERROR;
                }
            }
            if started.elapsed() >= STOP_WAIT {
                err_line(&msg(
                    lang,
                    Msg::ErrIndexerStillRunning,
                    &[("secs", &STOP_WAIT.as_secs().to_string())],
                ));
                return ERROR;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out = Out::new(std::io::stdout().lock());
        if let Err(e) = out
            .line(t(lang, Msg::IndexerStopped))
            .and_then(|()| out.flush())
        {
            return output_error(lang, &e);
        }
        HITS
    }

    /// `status` answered by the indexer; `rescan` hands it a reindex,
    /// which runs in the background.
    fn status_remote(lang: Lang, rescan: bool, remote: &mut Remote) -> Result<u8, Failure> {
        if rescan {
            remote.reindex()?;
        }
        let volumes = remote.status()?;
        for v in &volumes {
            for w in &v.warnings {
                err_line(&msg(
                    lang,
                    Msg::Warning,
                    &[("root", &v.root), ("detail", &w.message(lang))],
                ));
            }
        }
        let code = print_status(lang, Some(remote.elevated()), &volumes);
        if rescan && code == HITS {
            err_line(t(lang, Msg::ReindexStarted));
        }
        Ok(code)
    }

    /// `status` over volumes loaded here (`rescan`: walked or scanned
    /// again).
    fn status_local(lang: Lang, rescan: bool) -> u8 {
        let Some(volumes) = load_here(lang, rescan) else {
            return ERROR;
        };
        let statuses: Vec<VolumeStatus> = volumes
            .iter()
            .map(|v| output::volume_status(v, index_age(v)))
            .collect();
        print_status(lang, None, &statuses)
    }

    /// The indexer line and one line per volume; `running` as for
    /// [`output::indexer_line`].
    fn print_status(lang: Lang, running: Option<bool>, volumes: &[VolumeStatus]) -> u8 {
        let mut out = Out::new(std::io::stdout().lock());
        let written = out
            .line(&output::indexer_line(lang, running))
            .and_then(|()| {
                volumes
                    .iter()
                    .try_for_each(|v| out.line(&output::status_line(lang, v)))
            })
            .and_then(|()| out.flush());
        if let Err(e) = written {
            return output_error(lang, &e);
        }
        if volumes.is_empty() {
            err_line(t(lang, Msg::ErrNoVolumes));
            return ERROR;
        }
        HITS
    }

    /// Age of the index file `v` was loaded from or saved to; `None` when
    /// there is none.
    fn index_age(v: &LoadedVolume) -> Option<Duration> {
        let file = v.index_file.as_ref()?;
        let modified = std::fs::metadata(file).and_then(|m| m.modified()).ok()?;
        Some(
            SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default(),
        )
    }

    /// Loads every volume here and reports problems on stderr. Returns the
    /// volumes; `None` (after an error message) when no volume loaded.
    ///
    /// Elevated, the index files are the protected ones the elevated
    /// indexer uses; the folder is held while they are written. Not
    /// elevated, they are the data folder's, and the elevated indexer's
    /// (which the user may read, not write) are read too: the newer file
    /// of a volume loaded as saved is used.
    fn load_here(lang: Lang, rescan: bool) -> Option<Vec<LoadedVolume>> {
        // The settings' exclusions apply here too. An unusable settings
        // file means the defaults; the indexer logs why.
        let dir = match paths::data_dir() {
            Ok(dir) => dir,
            Err(e) => {
                err_line(&format!("cari: {e}"));
                return None;
            }
        };
        let _ = load::apply_settings(&dir);
        let (volumes, errors) = if cari_win::is_elevated() {
            let sid = cari_win::current_user_sid().unwrap_or_default();
            let protected = match cari_cli::hooks::protected_dir(&dir, &sid) {
                Ok(p) => p,
                Err(e) => {
                    err_line(&format!(
                        "cari: {}",
                        cari_cli::hooks::protected_dir_problem(&dir, &e)
                    ));
                    return None;
                }
            };
            let never = std::sync::atomic::AtomicBool::new(false);
            load::load_all_at(protected.path(), rescan, &never, true)
        } else {
            let indexer_dir = paths::indexer_dir(&dir);
            load::load_all_also_reading(
                &dir,
                &indexer_dir,
                rescan,
                &std::sync::atomic::AtomicBool::new(false),
            )
        };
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
    /// profile list could only be read in part, top-level folders holding a
    /// profile hive are hidden too; a warning says so. Folders that cannot
    /// be listed are already hidden whole by `default_hidden_prefixes`.
    fn hidden_sets(lang: Lang, volumes: &[LoadedVolume]) -> Vec<FixedBitSet> {
        let sid = cari_win::current_user_sid().unwrap_or_else(|_| {
            warning_line(lang, &LoadWarning::SidUnknown);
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
            warning_line(lang, &LoadWarning::PrivacyIncomplete);
        }
        built.into_iter().map(|(set, _)| set).collect()
    }

    #[cfg(test)]
    mod tests {
        use cari_ipc::proto::{
            MAX_REQUEST, MAX_RESPONSE, Request, Response, read_frame, write_frame,
        };

        use super::*;

        fn denied() -> Failure {
            Failure::Indexer(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "not the Cari indexer: C:\\x.exe",
            ))
        }

        #[test]
        fn henti_exits_2_for_a_pipe_owned_by_another_program() {
            assert_eq!(stop_connected(Lang::En, Err(denied()), "unused"), ERROR);
        }

        #[test]
        fn henti_exits_2_for_an_indexer_of_another_version_that_is_gone() {
            assert_eq!(
                stop_connected(Lang::En, Err(Failure::OldIndexer), "unused"),
                ERROR
            );
        }

        /// A pipe server in this test process standing in for an indexer
        /// of another version: answers the first request with `answer`,
        /// then goes away.
        fn other_version(
            answer: fn(&Request) -> Response,
        ) -> (String, std::thread::JoinHandle<()>) {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                r"\\.\pipe\cari-henti-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            );
            let sid = cari_win::current_user_sid().unwrap();
            let server = cari_ipc::pipe::PipeServer::bind(&name, &sid).unwrap();
            let t = std::thread::spawn(move || {
                let (mut conn, _) = server.accept().unwrap();
                let req: Request = read_frame(&mut conn, MAX_REQUEST).unwrap();
                write_frame(&mut conn, &answer(&req), MAX_RESPONSE).unwrap();
                let _ = read_frame::<_, Request>(&mut conn, MAX_REQUEST);
            });
            (name, t)
        }

        #[test]
        fn henti_stops_an_indexer_of_another_version_without_hello() {
            fn stops(req: &Request) -> Response {
                match req {
                    Request::Shutdown => Response::Ok,
                    other => panic!("Shutdown first expected, got {other:?}"),
                }
            }
            let (name, t) = other_version(stops);
            assert_eq!(
                stop_connected(Lang::En, Err(Failure::OldIndexer), &name),
                HITS
            );
            t.join().unwrap();
        }

        #[test]
        fn henti_exits_2_when_an_older_indexer_refuses() {
            fn refuses(_: &Request) -> Response {
                Response::Error {
                    seq: 0,
                    message: "Hello expected first.".into(),
                }
            }
            let (name, t) = other_version(refuses);
            assert_eq!(
                stop_connected(Lang::En, Err(Failure::OldIndexer), &name),
                ERROR
            );
            t.join().unwrap();
        }

        fn busy_pipe_name() -> String {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            format!(
                r"\\.\pipe\cari-henti-busy-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            )
        }

        #[test]
        fn henti_waits_for_a_busy_indexer() {
            let name = busy_pipe_name();
            let sid = cari_win::current_user_sid().unwrap();
            let server = cari_ipc::pipe::PipeServer::bind(&name, &sid).unwrap();
            // The one listening instance taken: busy until it is accepted.
            let held = cari_ipc::pipe::PipeClient::connect_unchecked(&name, Duration::from_secs(1))
                .unwrap();
            let t = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                drop(server.accept().unwrap());
                let (mut conn, _) = server.accept().unwrap();
                let _: Request = read_frame(&mut conn, MAX_REQUEST).unwrap();
                let hello = Response::Hello {
                    version: cari_ipc::proto::PROTO_VERSION,
                    elevated: false,
                    pid: 1,
                };
                write_frame(&mut conn, &hello, MAX_RESPONSE).unwrap();
                let _ = read_frame::<_, Request>(&mut conn, MAX_REQUEST);
            });
            let connected = connect_for_stop(&name, Duration::from_secs(10));
            assert!(connected.is_ok(), "busy was taken for gone");
            drop(connected);
            drop(held);
            t.join().unwrap();
        }

        #[test]
        fn henti_exits_2_when_the_indexer_stays_busy() {
            let name = busy_pipe_name();
            let sid = cari_win::current_user_sid().unwrap();
            let _server = cari_ipc::pipe::PipeServer::bind(&name, &sid).unwrap();
            let _held =
                cari_ipc::pipe::PipeClient::connect_unchecked(&name, Duration::from_secs(1))
                    .unwrap();
            let connected = connect_for_stop(&name, Duration::from_millis(300));
            assert!(
                matches!(&connected, Err(Failure::Indexer(e)) if e.kind() == std::io::ErrorKind::TimedOut),
                "busy, not gone"
            );
            assert_eq!(stop_connected(Lang::En, connected, &name), ERROR);
        }

        #[test]
        fn henti_exits_1_when_no_indexer_answers() {
            let gone = Failure::Indexer(std::io::Error::from(std::io::ErrorKind::NotFound));
            assert_eq!(stop_connected(Lang::En, Err(gone), "unused"), NO_HITS);
        }

        #[test]
        fn henti_waits_long_enough_for_a_cancelled_reindex() {
            assert!(STOP_WAIT >= Duration::from_secs(60));
        }
    }
}
