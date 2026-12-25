//! Bilingual (Bahasa Melayu / English) user-facing text.

/// Display language.
///
/// Variant order is part of the IPC wire format (postcard encodes the
/// index); bump `cari_ipc::proto::PROTO_VERSION` if it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Lang {
    Ms,
    En,
}

/// Message identifiers. Templates may contain placeholders in braces (`{pos}`,
/// `{detail}`, `{n}`, `{total}`, `{ms}`, `{root}`, `{roots}`, `{age}`,
/// `{mode}`, `{shown}`, `{indexed}`, `{key}`), which the caller substitutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    ErrUnclosedQuote,
    ErrBadRegex,
    ErrBadSize,
    ErrBadDate,
    ErrUnknownField,
    ErrDangling,
    ErrTooComplex,
    /// Search summary: `{n}` shown, `{total}` matched, `{ms}` milliseconds.
    Summary,
    /// Appended to [`Msg::Summary`] when some volume's index may be out of
    /// date: `{roots}` names those volumes.
    SummaryStale,
    /// Heading of the suggestions after a search that found nothing.
    DidYouMean,
    ModeFast,
    ModeSlow,
    /// The index may be missing recent changes.
    Stale,
    /// The index is up to date.
    Current,
    /// `{n}` entries in a volume's index.
    Entries,
    /// Age `{age}` of a volume's index file.
    IndexAge,
    /// The volume has no index file.
    NoIndexFile,
    AgeSeconds,
    AgeMinutes,
    AgeHours,
    AgeDays,
    /// Volume `{root}` could not be loaded: `{detail}`.
    ErrLoad,
    /// Volume `{root}` loaded with a problem: `{detail}`.
    Warning,
    /// The index of `{root}` could not be saved: `{detail}`.
    ErrSave,
    ErrNoVolumes,
    /// Writing the results failed: `{detail}`.
    ErrOutput,
    /// A warning that belongs to no volume: `{detail}` is its text.
    WarningLine,
    /// [`LoadWarning::FastModeUnavailable`]: `{detail}` from the OS.
    WarnFastModeUnavailable,
    /// [`LoadWarning::JournalUnavailable`]: `{detail}` from the OS.
    WarnJournalUnavailable,
    /// [`LoadWarning::RootUnreadable`]: `{detail}` from the OS.
    WarnRootUnreadable,
    /// [`LoadWarning::SaveFailed`]: `{detail}` from the OS.
    WarnSaveFailed,
    /// [`LoadWarning::PrivacyIncomplete`].
    WarnPrivacyIncomplete,
    /// [`LoadWarning::SidUnknown`].
    WarnSidUnknown,
    /// Placeholder text of the search window's search box.
    UiSearchHint,
    /// First line of `status` when the indexer answered: `{mode}` is
    /// [`Msg::ModeFast`] or [`Msg::ModeSlow`].
    IndexerRunning,
    /// First line of `status` when no indexer answered.
    IndexerNotRunning,
    /// `indeks-semula` handed to the running indexer.
    ReindexStarted,
    /// `henti`: the indexer stopped (and saved its indexes).
    IndexerStopped,
    /// `henti` with no indexer running.
    IndexerStopNotRunning,
    /// `henti`: the indexer's pipe stayed busy for `{secs}` seconds.
    IndexerStopBusy,
    /// Hotkey refusals (settings).
    HotkeyEmpty,
    /// `{text}`: the hotkey as written.
    HotkeyEmptyPart,
    /// `{part}`: the modifier written twice.
    HotkeyRepeated,
    HotkeyTwoKeys,
    /// `{part}`: the unknown key.
    HotkeyUnknownKey,
    HotkeyNoKey,
    HotkeyTypingKey,
    /// `{path}` will not be recycled: `{why}` (one of the `RecycleWhy*`).
    RecycleRefused,
    RecycleWhyNul,
    RecycleWhyWildcard,
    RecycleWhyNotFull,
    RecycleWhyDotPart,
    RecycleWhyRoot,
    RecycleWhyTooLong,
    /// The shell's own error `{code}` from moving files.
    ShellOpError,
    /// `henti`: the indexer agreed to stop but still runs after `{secs}` s.
    ErrIndexerStillRunning,
    /// Appended to [`Msg::Summary`] when the results may be out of date but
    /// which volumes is not known.
    SummaryStaleGeneric,
    /// The running indexer is an older version that this CLI cannot talk
    /// to; the volumes are loaded here instead.
    WarnOldIndexer,
    /// Status line of the search window: `{shown}` rows loaded of `{total}`
    /// hits, `{indexed}` entries searched, `{ms}` milliseconds.
    UiStatus,
    /// The indexer kept dropping the search, so the window stopped asking.
    UiSearchInterrupted,
    /// The search window's age of an entry changed under a minute ago.
    UiAgoNow,
    /// `{n}` minutes ago (search window).
    UiAgoMinutes,
    /// `{n}` hours ago (search window).
    UiAgoHours,
    /// One day ago (search window).
    UiAgoDay,
    /// `{n}` days ago (search window).
    UiAgoDays,
    UiColName,
    UiColPath,
    UiColSize,
    UiColModified,
    UiColCreated,
    /// Header menu item that shows or hides the Created column.
    UiShowCreated,
    /// The slow-mode banner (spec §7.3).
    UiSlowMode,
    /// The banner's button that launches the elevated indexer.
    UiRunAsAdmin,
    /// The connection to the indexer was lost.
    UiIndexerLost,
    /// The index is being loaded or the indexer reached.
    UiLoading,
    /// `{roots}`' indexes may be missing recent changes.
    UiStaleRoots,
    /// The user refused UAC when launching the indexer from the banner.
    UiLaunchRefused,
    /// The launched indexer did not answer in time.
    UiLaunchNoAnswer,
    /// The indexer could not be launched: `{detail}`.
    UiLaunchFailed,
    /// The banner's button launched the indexer; waiting for it.
    UiLaunching,
    /// The indexer's pipe is held by another program.
    UiPipeTaken,
    /// The indexer launched from the window exited at once; `{code}` and
    /// the `{reason}` it logged.
    UiIndexerExited,
    /// As [`Msg::UiIndexerExited`], with no reason logged.
    UiIndexerExitedNoReason,
    /// The same search was answered too late twice running.
    UiSearchTooSlow,
    /// An indexer of another version of Cari was running; it was asked to
    /// stop and did.
    UiOldIndexerStopped,
    /// An indexer of another version of Cari is running and would not stop.
    UiOldIndexerRunning,
    /// Local mode could not load the index: `{detail}`.
    UiLocalLoadFailed,
    /// A shell action failed: `{detail}`.
    UiActionFailed,
    /// Enter opened only the first `{n}` of `{total}` selected files.
    UiOpenedSome,
    UiSettings,
    UiSetLang,
    /// The language choice that follows Windows.
    UiSetLangAuto,
    UiSetHotkey,
    UiSetStartWithWindows,
    UiSetAutoUpdate,
    UiSetExcludedVolumes,
    UiSetExcludedFolders,
    UiSetShowSystem,
    UiSetShowAll,
    UiSave,
    UiCancel,
    /// The settings could not be saved: `{detail}`.
    UiSaveFailed,
    /// The hotkey text is not valid: `{detail}`.
    UiHotkeyInvalid,
    UiElevatedWindow,
    /// Another program holds the hotkey `{key}`: `{detail}`.
    UiHotkeyTaken,
    /// The tray menu's item that shows the window.
    TrayShow,
    /// The tray menu's item that opens the settings.
    TraySettings,
    /// The tray menu's item that ends Cari (window, tray and indexer).
    TrayExit,
    /// `cari buang` without administrator rights removed only the Run
    /// entry; the task or the protected folder remains.
    UninstallNeedsAdmin,
    /// `cari buang` removed everything it may; `{dir}` is the data folder
    /// the user may delete.
    UninstallDone,
    /// The install folder `{dir}` exists with permissions that let others
    /// change it.
    AutostartUnsafeDir,
    /// An elevated role (`--autostart-on`, ...) was started without
    /// administrator rights.
    AutostartNotElevated,
    /// `cari buang` removed what it may, but the install folder goes only
    /// at the next restart; `{dir}` is the data folder the user may delete.
    UninstallDoneAtReboot,
    /// Unelevated `cari buang` could not tell whether the logon task
    /// remains; `{detail}` is the OS error.
    UninstallTaskUnknown,
    /// The exe could not be put at `{path}`; `{detail}` is the OS error.
    AutostartInstallFailed,
    /// The source exe `{path}` is a link or not a file.
    AutostartSourceNotFile,
    /// The source exe `{path}` is larger than `{max}` bytes.
    AutostartSourceTooLarge,
    /// The file at `{path}` is not the exe this process runs from (the one
    /// approved in UAC).
    AutostartSourceNotImage,
    /// The install exe path `{path}` has no folder.
    AutostartNoFolder,
    /// The user of this process's token is unknown; `{detail}`.
    AutostartNoUser,
    /// The installed indexer's update record at `{path}` could not be
    /// removed; `{detail}`.
    AutostartStateNotReset,
    /// The indexer pipe belongs to another program; `{detail}`.
    StopNotCari,
    /// An indexer of another version would not stop.
    StopOtherVersion,
    /// The indexer refused to stop; `{detail}` is its reason.
    StopRefused,
    /// The indexer did not answer; `{detail}`.
    StopNoAnswer,
    /// The indexer pipe could not be checked; `{detail}`.
    StopPipe,
    /// The status line after an update was put on disk: `{version}`.
    UiUpdated,
    /// Why the start-with-Windows checkbox cannot be changed.
    UiAutostartNeedsAdmin,
    /// The settings view's uninstall button.
    UiUninstall,
    /// The uninstall button once clicked: a second click removes Cari.
    UiUninstallConfirm,
    /// Start with Windows was turned on.
    UiAutostartOn,
    /// Start with Windows was turned off.
    UiAutostartOff,
    /// Start with Windows could not be changed; `{detail}` is why.
    UiAutostartFailed,
    /// Cari could not be removed; `{detail}` is why.
    UiUninstallFailed,
    /// Cari was removed; `{dir}` is the data folder the user may delete.
    UiUninstalled,
    /// The button that opens the data folder after an uninstall.
    UiOpenFolder,
    /// An elevated helper exited with `{code}` and logged no reason.
    UiHelperExitCode,
    /// An elevated helper did not finish in `{secs}` seconds.
    UiHelperTimedOut,
}

/// Look up the text template for `m` in `lang`.
pub fn t(lang: Lang, m: Msg) -> &'static str {
    match (lang, m) {
        (Lang::Ms, Msg::ErrUnclosedQuote) => "Tanda petikan tidak ditutup pada kedudukan {pos}",
        (Lang::En, Msg::ErrUnclosedQuote) => "Unclosed quote at position {pos}",
        (Lang::Ms, Msg::ErrBadRegex) => "Regex tidak sah pada kedudukan {pos}: {detail}",
        (Lang::En, Msg::ErrBadRegex) => "Invalid regex at position {pos}: {detail}",
        (Lang::Ms, Msg::ErrBadSize) => {
            "Saiz tidak sah pada kedudukan {pos}: \"{detail}\" (contoh: size:>100mb atau size:1kb..2kb)"
        }
        (Lang::En, Msg::ErrBadSize) => {
            "Invalid size at position {pos}: \"{detail}\" (examples: size:>100mb or size:1kb..2kb)"
        }
        (Lang::Ms, Msg::ErrBadDate) => {
            "Tarikh tidak sah pada kedudukan {pos}: \"{detail}\" (contoh: dm:2026-12 atau dm:hari-ini)"
        }
        (Lang::En, Msg::ErrBadDate) => {
            "Invalid date at position {pos}: \"{detail}\" (examples: dm:2026-12 or dm:today)"
        }
        (Lang::Ms, Msg::ErrUnknownField) => {
            "Medan tidak dikenali pada kedudukan {pos}: \"{detail}\""
        }
        (Lang::En, Msg::ErrUnknownField) => "Unknown field at position {pos}: \"{detail}\"",
        (Lang::Ms, Msg::ErrTooComplex) => "Pertanyaan terlalu kompleks",
        (Lang::En, Msg::ErrTooComplex) => "Query is too complex",
        (Lang::Ms, Msg::ErrDangling) => {
            "Pertanyaan tidak lengkap pada kedudukan {pos}: operator atau medan tiada nilai"
        }
        (Lang::En, Msg::ErrDangling) => {
            "Incomplete query at position {pos}: operator or field has no value"
        }
        (Lang::Ms, Msg::Summary) => "{n} daripada {total} hasil ({ms} ms)",
        (Lang::En, Msg::Summary) => "{n} of {total} results ({ms} ms)",
        (Lang::Ms, Msg::SummaryStale) => " · {roots} mungkin lapuk",
        (Lang::En, Msg::SummaryStale) => " · {roots} may be stale",
        (Lang::Ms, Msg::DidYouMean) => "Mungkin maksud anda:",
        (Lang::En, Msg::DidYouMean) => "Did you mean:",
        (Lang::Ms, Msg::ModeFast) => "laju",
        (Lang::En, Msg::ModeFast) => "fast",
        (Lang::Ms, Msg::ModeSlow) => "perlahan",
        (Lang::En, Msg::ModeSlow) => "slow",
        (Lang::Ms, Msg::Stale) => "lapuk",
        (Lang::En, Msg::Stale) => "stale",
        (Lang::Ms, Msg::Current) => "terkini",
        (Lang::En, Msg::Current) => "current",
        (Lang::Ms, Msg::Entries) => "{n} entri",
        (Lang::En, Msg::Entries) => "{n} entries",
        (Lang::Ms, Msg::IndexAge) => "indeks {age}",
        (Lang::En, Msg::IndexAge) => "index {age}",
        (Lang::Ms, Msg::NoIndexFile) => "tiada fail indeks",
        (Lang::En, Msg::NoIndexFile) => "no index file",
        (Lang::Ms, Msg::AgeSeconds) => "{n} saat",
        (Lang::En, Msg::AgeSeconds) => "{n} s",
        (Lang::Ms, Msg::AgeMinutes) => "{n} minit",
        (Lang::En, Msg::AgeMinutes) => "{n} min",
        (Lang::Ms, Msg::AgeHours) => "{n} jam",
        (Lang::En, Msg::AgeHours) => "{n} h",
        (Lang::Ms, Msg::AgeDays) => "{n} hari",
        (Lang::En, Msg::AgeDays) => "{n} d",
        (Lang::Ms, Msg::ErrLoad) => "{root}: tidak dapat dimuatkan: {detail}",
        (Lang::En, Msg::ErrLoad) => "{root}: could not be loaded: {detail}",
        (Lang::Ms, Msg::Warning) => "{root}: amaran: {detail}",
        (Lang::En, Msg::Warning) => "{root}: warning: {detail}",
        (Lang::Ms, Msg::ErrSave) => "{root}: indeks tidak dapat disimpan: {detail}",
        (Lang::En, Msg::ErrSave) => "{root}: the index could not be saved: {detail}",
        (Lang::Ms, Msg::ErrNoVolumes) => "Tiada volum dapat dimuatkan",
        (Lang::En, Msg::ErrNoVolumes) => "No volume could be loaded",
        (Lang::Ms, Msg::ErrOutput) => "Hasil tidak dapat ditulis: {detail}",
        (Lang::En, Msg::ErrOutput) => "Could not write the results: {detail}",
        (Lang::Ms, Msg::WarningLine) => "Amaran: {detail}",
        (Lang::En, Msg::WarningLine) => "Warning: {detail}",
        (Lang::Ms, Msg::WarnFastModeUnavailable) => {
            "mod pantas tidak tersedia ({detail}); folder diimbas satu demi satu"
        }
        (Lang::En, Msg::WarnFastModeUnavailable) => {
            "fast mode unavailable ({detail}); folders walked"
        }
        (Lang::Ms, Msg::WarnJournalUnavailable) => {
            "jurnal USN tidak tersedia ({detail}); setiap larian akan mengimbas semula"
        }
        (Lang::En, Msg::WarnJournalUnavailable) => {
            "USN journal unavailable ({detail}); every run will rescan"
        }
        (Lang::Ms, Msg::WarnRootUnreadable) => {
            "akar volum tidak dapat dibaca ({detail}); indeks tersimpan dikekalkan"
        }
        (Lang::En, Msg::WarnRootUnreadable) => {
            "the root could not be read ({detail}); saved index kept"
        }
        (Lang::Ms, Msg::WarnSaveFailed) => "indeks tidak dapat disimpan ({detail})",
        (Lang::En, Msg::WarnSaveFailed) => "the index could not be saved ({detail})",
        (Lang::Ms, Msg::WarnPrivacyIncomplete) => {
            "senarai profil pengguna tidak dapat dibaca sepenuhnya; folder peringkat atas yang mengandungi profil pengguna turut disembunyikan"
        }
        (Lang::En, Msg::WarnPrivacyIncomplete) => {
            "the list of user profiles could not be read in full; top-level folders that hold a user profile are hidden too"
        }
        (Lang::Ms, Msg::WarnSidUnknown) => {
            "akaun semasa tidak dapat dikenal pasti; semua folder pengguna disembunyikan"
        }
        (Lang::En, Msg::WarnSidUnknown) => {
            "the current account could not be identified; every user folder is hidden"
        }
        (Lang::Ms, Msg::UiSearchHint) => "Cari fail dan folder",
        (Lang::En, Msg::UiSearchHint) => "Search files and folders",
        (Lang::Ms, Msg::IndexerRunning) => "pengindeks: berjalan ({mode})",
        (Lang::En, Msg::IndexerRunning) => "indexer: running ({mode})",
        (Lang::Ms, Msg::IndexerNotRunning) => "pengindeks: tidak berjalan",
        (Lang::En, Msg::IndexerNotRunning) => "indexer: not running",
        (Lang::Ms, Msg::ReindexStarted) => {
            "Pengindeks sedang membina semula indeks di latar; jalankan status untuk melihat kemajuannya"
        }
        (Lang::En, Msg::ReindexStarted) => {
            "The indexer is rebuilding the index in the background; run status to follow it"
        }
        (Lang::Ms, Msg::IndexerStopped) => "Pengindeks dihentikan.",
        (Lang::En, Msg::IndexerStopped) => "Indexer stopped.",
        (Lang::Ms, Msg::IndexerStopNotRunning) => "Pengindeks tidak berjalan.",
        (Lang::En, Msg::IndexerStopNotRunning) => "The indexer is not running.",
        (Lang::Ms, Msg::HotkeyEmpty) => "kosong",
        (Lang::En, Msg::HotkeyEmpty) => "empty",
        (Lang::Ms, Msg::HotkeyEmptyPart) => "bahagian kosong dalam \"{text}\"",
        (Lang::En, Msg::HotkeyEmptyPart) => "empty part in \"{text}\"",
        (Lang::Ms, Msg::HotkeyRepeated) => "\"{part}\" berulang",
        (Lang::En, Msg::HotkeyRepeated) => "\"{part}\" repeated",
        (Lang::Ms, Msg::HotkeyTwoKeys) => "lebih daripada satu kekunci dalam \"{text}\"",
        (Lang::En, Msg::HotkeyTwoKeys) => "more than one key in \"{text}\"",
        (Lang::Ms, Msg::HotkeyUnknownKey) => "kekunci tidak dikenali \"{part}\"",
        (Lang::En, Msg::HotkeyUnknownKey) => "unknown key \"{part}\"",
        (Lang::Ms, Msg::HotkeyNoKey) => "tiada kekunci selain Ctrl/Alt/Shift/Win",
        (Lang::En, Msg::HotkeyNoKey) => "no key besides Ctrl/Alt/Shift/Win",
        (Lang::Ms, Msg::HotkeyTypingKey) => {
            "perlu Ctrl, Alt atau Win (kekunci ini digunakan untuk menaip)"
        }
        (Lang::En, Msg::HotkeyTypingKey) => "needs Ctrl, Alt or Win (this key is used for typing)",
        (Lang::Ms, Msg::RecycleRefused) => {
            "Cari tidak akan memindahkan {path} ke Tong Kitar Semula: {why}"
        }
        (Lang::En, Msg::RecycleRefused) => "Cari will not recycle {path}: {why}",
        (Lang::Ms, Msg::RecycleWhyNul) => "ia mengandungi aksara NUL",
        (Lang::En, Msg::RecycleWhyNul) => "it holds a NUL character",
        (Lang::Ms, Msg::RecycleWhyWildcard) => {
            "ia mengandungi * atau ?, yang dibaca oleh shell sebagai kad liar"
        }
        (Lang::En, Msg::RecycleWhyWildcard) => {
            "it holds * or ?, which the shell reads as wildcards"
        }
        (Lang::Ms, Msg::RecycleWhyNotFull) => "ia bukan laluan penuh",
        (Lang::En, Msg::RecycleWhyNotFull) => "it is not a full path",
        (Lang::Ms, Msg::RecycleWhyDotPart) => "ia mengandungi bahagian . atau ..",
        (Lang::En, Msg::RecycleWhyDotPart) => "it holds a . or .. part",
        (Lang::Ms, Msg::RecycleWhyRoot) => "ia akar pemacu atau perkongsian",
        (Lang::En, Msg::RecycleWhyRoot) => "it is a drive or share root",
        (Lang::Ms, Msg::RecycleWhyTooLong) => "ia lebih panjang daripada 259 aksara",
        (Lang::En, Msg::RecycleWhyTooLong) => "it is longer than 259 characters",
        (Lang::Ms, Msg::ShellOpError) => "Windows Explorer menolak (kod {code})",
        (Lang::En, Msg::ShellOpError) => "Windows Explorer refused (code {code})",
        (Lang::Ms, Msg::IndexerStopBusy) => {
            "Pengindeks sibuk dan tidak menerima sambungan dalam masa {secs} s"
        }
        (Lang::En, Msg::IndexerStopBusy) => {
            "The indexer is busy and took no connection within {secs} s"
        }
        (Lang::Ms, Msg::ErrIndexerStillRunning) => {
            "Pengindeks bersetuju berhenti tetapi masih berjalan selepas {secs} s"
        }
        (Lang::En, Msg::ErrIndexerStillRunning) => {
            "The indexer agreed to stop but is still running after {secs} s"
        }
        (Lang::Ms, Msg::SummaryStaleGeneric) => " · hasil mungkin lapuk",
        (Lang::En, Msg::SummaryStaleGeneric) => " · results may be stale",
        (Lang::Ms, Msg::WarnOldIndexer) => {
            "Pengindeks yang berjalan ialah versi lebih lama; indeks dimuatkan di sini"
        }
        (Lang::En, Msg::WarnOldIndexer) => {
            "The running indexer is an older version; loading the index here instead"
        }
        (Lang::Ms, Msg::UiStatus) => {
            "{shown} daripada {total} hasil · {indexed} fail diindeks · {ms} ms"
        }
        (Lang::En, Msg::UiStatus) => {
            "{shown} of {total} results · {indexed} files indexed · {ms} ms"
        }
        (Lang::Ms, Msg::UiSearchInterrupted) => "Carian terganggu, cuba lagi",
        (Lang::En, Msg::UiSearchInterrupted) => "Search interrupted, try again",
        (Lang::Ms, Msg::UiAgoNow) => "baru sahaja",
        (Lang::En, Msg::UiAgoNow) => "just now",
        (Lang::Ms, Msg::UiAgoMinutes) => "{n} minit",
        (Lang::En, Msg::UiAgoMinutes) => "{n} min",
        (Lang::Ms, Msg::UiAgoHours) => "{n} jam",
        (Lang::En, Msg::UiAgoHours) => "{n} h",
        (Lang::Ms, Msg::UiAgoDay) => "1 hari",
        (Lang::En, Msg::UiAgoDay) => "1 day",
        (Lang::Ms, Msg::UiAgoDays) => "{n} hari",
        (Lang::En, Msg::UiAgoDays) => "{n} days",
        (Lang::Ms, Msg::UiColName) => "Nama",
        (Lang::En, Msg::UiColName) => "Name",
        (Lang::Ms, Msg::UiColPath) => "Laluan",
        (Lang::En, Msg::UiColPath) => "Path",
        (Lang::Ms, Msg::UiColSize) => "Saiz",
        (Lang::En, Msg::UiColSize) => "Size",
        (Lang::Ms, Msg::UiColModified) => "Diubah",
        (Lang::En, Msg::UiColModified) => "Modified",
        (Lang::Ms, Msg::UiColCreated) => "Dicipta",
        (Lang::En, Msg::UiColCreated) => "Created",
        (Lang::Ms, Msg::UiShowCreated) => "Tunjuk lajur Dicipta",
        (Lang::En, Msg::UiShowCreated) => "Show the Created column",
        (Lang::Ms, Msg::UiSlowMode) => {
            "Mod perlahan: jalankan sebagai pentadbir untuk kelajuan penuh"
        }
        (Lang::En, Msg::UiSlowMode) => "Slow mode: run as administrator for full speed",
        (Lang::Ms, Msg::UiRunAsAdmin) => "Jalankan sebagai pentadbir",
        (Lang::En, Msg::UiRunAsAdmin) => "Run as administrator",
        (Lang::Ms, Msg::UiIndexerLost) => "Pengindeks terputus; menyambung semula…",
        (Lang::En, Msg::UiIndexerLost) => "Indexer disconnected; reconnecting…",
        (Lang::Ms, Msg::UiLoading) => "Memuatkan indeks…",
        (Lang::En, Msg::UiLoading) => "Loading the index…",
        (Lang::Ms, Msg::UiStaleRoots) => "Indeks {roots} mungkin lapuk",
        (Lang::En, Msg::UiStaleRoots) => "The index of {roots} may be stale",
        (Lang::Ms, Msg::UiLaunchRefused) => {
            "Kebenaran pentadbir ditolak; Cari kekal dalam mod perlahan"
        }
        (Lang::En, Msg::UiLaunchRefused) => {
            "Administrator rights were refused; Cari stays in slow mode"
        }
        (Lang::Ms, Msg::UiLaunchNoAnswer) => {
            "Pengindeks tidak menjawab; Cari kekal dalam mod perlahan"
        }
        (Lang::En, Msg::UiLaunchNoAnswer) => "The indexer did not answer; Cari stays in slow mode",
        (Lang::Ms, Msg::UiLaunchFailed) => "Pengindeks tidak dapat dilancarkan: {detail}",
        (Lang::En, Msg::UiLaunchFailed) => "The indexer could not be launched: {detail}",
        (Lang::Ms, Msg::UiLaunching) => "Melancarkan pengindeks…",
        (Lang::En, Msg::UiLaunching) => "Starting indexer…",
        (Lang::Ms, Msg::UiPipeTaken) => {
            "Paip pengindeks digunakan oleh program lain; Cari berjalan dalam mod perlahan"
        }
        (Lang::En, Msg::UiPipeTaken) => {
            "Another program holds the indexer's pipe; Cari runs in slow mode"
        }
        (Lang::Ms, Msg::UiIndexerExited) => {
            "Pengindeks berhenti sebaik dimulakan (kod {code}): {reason}"
        }
        (Lang::En, Msg::UiIndexerExited) => {
            "The indexer stopped as soon as it started (code {code}): {reason}"
        }
        (Lang::Ms, Msg::UiIndexerExitedNoReason) => {
            "Pengindeks berhenti sebaik dimulakan (kod {code}). Lihat cari-indexer-user.log dalam folder data Cari"
        }
        (Lang::En, Msg::UiIndexerExitedNoReason) => {
            "The indexer stopped as soon as it started (code {code}). See cari-indexer-user.log in Cari's data folder"
        }
        (Lang::Ms, Msg::UiSearchTooSlow) => {
            "Carian ini terlalu lama (lebih 30 saat) dan dihentikan. Cuba perkataan yang lebih khusus"
        }
        (Lang::En, Msg::UiSearchTooSlow) => {
            "This search took too long (over 30 seconds) and was stopped. Try more specific words"
        }
        (Lang::Ms, Msg::UiOldIndexerStopped) => {
            "Pengindeks daripada versi Cari yang lain sedang berjalan; ia telah dihentikan"
        }
        (Lang::En, Msg::UiOldIndexerStopped) => {
            "An indexer from another version of Cari was running; it has been stopped"
        }
        (Lang::Ms, Msg::UiOldIndexerRunning) => {
            "Pengindeks daripada versi Cari yang lebih lama sedang berjalan dan tidak dapat dihentikan; Cari berjalan dalam mod perlahan. Tamatkannya dalam Task Manager atau mulakan semula komputer"
        }
        (Lang::En, Msg::UiOldIndexerRunning) => {
            "An indexer from an older version of Cari is running and could not be stopped; Cari runs in slow mode. End it in Task Manager or restart the computer"
        }
        (Lang::Ms, Msg::UiLocalLoadFailed) => "Indeks tidak dapat dimuatkan: {detail}",
        (Lang::En, Msg::UiLocalLoadFailed) => "The index could not be loaded: {detail}",
        (Lang::Ms, Msg::UiActionFailed) => "Tindakan gagal: {detail}",
        (Lang::En, Msg::UiActionFailed) => "Action failed: {detail}",
        (Lang::Ms, Msg::UiOpenedSome) => "{n} daripada {total} fail dibuka",
        (Lang::En, Msg::UiOpenedSome) => "Opened {n} of {total} files",
        (Lang::Ms, Msg::UiSettings) => "Tetapan",
        (Lang::En, Msg::UiSettings) => "Settings",
        (Lang::Ms, Msg::UiSetLang) => "Bahasa",
        (Lang::En, Msg::UiSetLang) => "Language",
        (Lang::Ms, Msg::UiSetLangAuto) => "Ikut Windows",
        (Lang::En, Msg::UiSetLangAuto) => "Same as Windows",
        (Lang::Ms, Msg::UiSetHotkey) => "Kekunci pantas",
        (Lang::En, Msg::UiSetHotkey) => "Hotkey",
        (Lang::Ms, Msg::UiSetStartWithWindows) => "Mula bersama Windows",
        (Lang::En, Msg::UiSetStartWithWindows) => "Start with Windows",
        (Lang::Ms, Msg::UiSetAutoUpdate) => "Kemas kini automatik",
        (Lang::En, Msg::UiSetAutoUpdate) => "Automatic updates",
        (Lang::Ms, Msg::UiSetExcludedVolumes) => "Volum dikecualikan (satu setiap baris)",
        (Lang::En, Msg::UiSetExcludedVolumes) => "Excluded volumes (one per line)",
        (Lang::Ms, Msg::UiSetExcludedFolders) => "Folder dikecualikan (satu setiap baris)",
        (Lang::En, Msg::UiSetExcludedFolders) => "Excluded folders (one per line)",
        (Lang::Ms, Msg::UiSetShowSystem) => "Papar fail tersembunyi/sistem",
        (Lang::En, Msg::UiSetShowSystem) => "Show hidden/system files",
        (Lang::Ms, Msg::UiSetShowAll) => "Papar semua fail (termasuk folder pengguna lain)",
        (Lang::En, Msg::UiSetShowAll) => "Show all files (including other users' folders)",
        (Lang::Ms, Msg::UiSave) => "Simpan",
        (Lang::En, Msg::UiSave) => "Save",
        (Lang::Ms, Msg::UiCancel) => "Batal",
        (Lang::En, Msg::UiCancel) => "Cancel",
        (Lang::Ms, Msg::UiSaveFailed) => "Tetapan tidak dapat disimpan: {detail}",
        (Lang::En, Msg::UiSaveFailed) => "The settings could not be saved: {detail}",
        (Lang::Ms, Msg::UiHotkeyInvalid) => "Kekunci pantas tidak sah: {detail}",
        (Lang::En, Msg::UiHotkeyInvalid) => "Invalid hotkey: {detail}",
        (Lang::Ms, Msg::UiElevatedWindow) => {
            "Tetingkap ini berjalan sebagai pentadbir: menyeret fail keluar tidak berfungsi, dan fail yang dibuka juga berjalan sebagai pentadbir"
        }
        (Lang::En, Msg::UiElevatedWindow) => {
            "This window runs as administrator: dragging files out does not work, and files you open run as administrator too"
        }
        (Lang::Ms, Msg::UiHotkeyTaken) => {
            "Kekunci pantas {key} sudah digunakan oleh program lain; pilih yang lain dalam Tetapan ({detail})"
        }
        (Lang::En, Msg::UiHotkeyTaken) => {
            "The hotkey {key} is already used by another program; choose another in Settings ({detail})"
        }
        (Lang::Ms, Msg::TrayShow) => "Tunjuk",
        (Lang::En, Msg::TrayShow) => "Show",
        (Lang::Ms, Msg::TraySettings) => "Tetapan",
        (Lang::En, Msg::TraySettings) => "Settings",
        (Lang::Ms, Msg::TrayExit) => "Keluar",
        (Lang::En, Msg::TrayExit) => "Exit",
        (Lang::Ms, Msg::UninstallNeedsAdmin) => {
            "Entri mula bersama Windows telah dibuang, tetapi Cari menambahnya semula apabila \
             dimulakan lagi selagi tugasnya ada. Jalankan `cari buang` dari terminal pentadbir \
             untuk membuang tugas, salinan dalam Program Files dan folder indeks yang dilindungi."
        }
        (Lang::En, Msg::UninstallNeedsAdmin) => {
            "The start-with-Windows entry was removed, but Cari adds it again at its next start \
             while its task remains. Run `cari buang` from an administrator terminal to remove \
             the task, the Program Files copy and the protected index folder."
        }
        (Lang::Ms, Msg::UninstallDone) => {
            "Cari telah dibuang daripada komputer ini. Tetapan dan fail indeks anda kekal dalam \
             {dir}; padam folder itu jika tidak diperlukan lagi."
        }
        (Lang::En, Msg::UninstallDone) => {
            "Cari was removed from this computer. Your settings and index files stay in {dir}; \
             delete that folder if you no longer need them."
        }
        (Lang::Ms, Msg::AutostartUnsafeDir) => {
            "Folder {dir} mempunyai kebenaran yang tidak selamat; padamkannya sebagai pentadbir \
             dan cuba lagi."
        }
        (Lang::En, Msg::AutostartUnsafeDir) => {
            "The folder {dir} has unsafe permissions; delete it as administrator and try again."
        }
        (Lang::Ms, Msg::AutostartNotElevated) => "Hak pentadbir diperlukan untuk ini.",
        (Lang::En, Msg::AutostartNotElevated) => "Administrator rights are needed for this.",
        (Lang::Ms, Msg::UninstallDoneAtReboot) => {
            "Cari telah dibuang; salinan dalam Program Files hilang selepas komputer dimulakan \
             semula. Tetapan dan fail indeks anda kekal dalam {dir}; padam folder itu jika \
             tidak diperlukan lagi."
        }
        (Lang::En, Msg::UninstallDoneAtReboot) => {
            "Cari was removed; the Program Files copy goes when the computer restarts. Your \
             settings and index files stay in {dir}; delete that folder if you no longer need \
             them."
        }
        (Lang::Ms, Msg::UninstallTaskUnknown) => {
            "Tidak dapat dipastikan sama ada tugas log masuk Cari masih ada ({detail})."
        }
        (Lang::En, Msg::UninstallTaskUnknown) => {
            "Cannot tell whether Cari's logon task remains ({detail})."
        }
        (Lang::Ms, Msg::AutostartInstallFailed) => "Tidak dapat memasang {path}: {detail}",
        (Lang::En, Msg::AutostartInstallFailed) => "Cannot install {path}: {detail}",
        (Lang::Ms, Msg::AutostartSourceNotFile) => "{path} bukan fail biasa; ia tidak digunakan.",
        (Lang::En, Msg::AutostartSourceNotFile) => "{path} is not a plain file; refusing it.",
        (Lang::Ms, Msg::AutostartSourceTooLarge) => "{path} lebih besar daripada {max} bait.",
        (Lang::En, Msg::AutostartSourceTooLarge) => "{path} is larger than {max} bytes.",
        (Lang::Ms, Msg::AutostartSourceNotImage) => {
            "{path} bukan program yang sedang berjalan (yang diluluskan dalam UAC); ia tidak \
             disalin."
        }
        (Lang::En, Msg::AutostartSourceNotImage) => {
            "{path} is not the program that runs (the one approved in UAC); refusing to copy it."
        }
        (Lang::Ms, Msg::AutostartNoFolder) => "{path} tiada folder.",
        (Lang::En, Msg::AutostartNoFolder) => "{path} has no folder.",
        (Lang::Ms, Msg::AutostartNoUser) => "Pengguna semasa tidak diketahui: {detail}",
        (Lang::En, Msg::AutostartNoUser) => "The current user is unknown: {detail}",
        (Lang::Ms, Msg::AutostartStateNotReset) => {
            "Rekod kemas kini {path} tidak dapat dibuang: {detail}"
        }
        (Lang::En, Msg::AutostartStateNotReset) => {
            "The update record {path} could not be removed: {detail}"
        }
        (Lang::Ms, Msg::StopNotCari) => "Paip pengindeks dipegang oleh program lain: {detail}",
        (Lang::En, Msg::StopNotCari) => "The indexer pipe is held by another program: {detail}",
        (Lang::Ms, Msg::StopOtherVersion) => "Pengindeks versi lain tidak mahu berhenti",
        (Lang::En, Msg::StopOtherVersion) => "An indexer of another version would not stop",
        (Lang::Ms, Msg::StopRefused) => "Pengindeks enggan berhenti: {detail}",
        (Lang::En, Msg::StopRefused) => "The indexer refused to stop: {detail}",
        (Lang::Ms, Msg::StopNoAnswer) => "Pengindeks tidak menjawab: {detail}",
        (Lang::En, Msg::StopNoAnswer) => "The indexer did not answer: {detail}",
        (Lang::Ms, Msg::StopPipe) => "Paip pengindeks tidak dapat disemak: {detail}",
        (Lang::En, Msg::StopPipe) => "The indexer pipe could not be checked: {detail}",
        // Spec §4 and §7.8: one line, no restart prompt (F22).
        (Lang::Ms, Msg::UiUpdated) => "Dikemas kini ke {version}",
        (Lang::En, Msg::UiUpdated) => "Updated to {version}",
        (Lang::Ms, Msg::UiAutostartNeedsAdmin) => {
            "Hanya ahli kumpulan Administrators boleh mengubah pilihan ini"
        }
        (Lang::En, Msg::UiAutostartNeedsAdmin) => {
            "Only members of the Administrators group can change this"
        }
        (Lang::Ms, Msg::UiUninstall) => "Buang Cari dari komputer ini",
        (Lang::En, Msg::UiUninstall) => "Remove Cari from this computer",
        (Lang::Ms, Msg::UiUninstallConfirm) => "Klik sekali lagi untuk membuang Cari",
        (Lang::En, Msg::UiUninstallConfirm) => "Click again to remove Cari",
        (Lang::Ms, Msg::UiAutostartOn) => "Cari kini bermula bersama Windows",
        (Lang::En, Msg::UiAutostartOn) => "Cari now starts with Windows",
        (Lang::Ms, Msg::UiAutostartOff) => "Cari tidak lagi bermula bersama Windows",
        (Lang::En, Msg::UiAutostartOff) => "Cari no longer starts with Windows",
        (Lang::Ms, Msg::UiAutostartFailed) => {
            "Pilihan mula bersama Windows tidak dapat diubah: {detail}"
        }
        (Lang::En, Msg::UiAutostartFailed) => "Start with Windows could not be changed: {detail}",
        (Lang::Ms, Msg::UiUninstallFailed) => "Cari tidak dapat dibuang: {detail}",
        (Lang::En, Msg::UiUninstallFailed) => "Cari could not be removed: {detail}",
        (Lang::Ms, Msg::UiUninstalled) => {
            "Cari telah dibuang daripada komputer ini. Tetapan dan fail indeks anda kekal dalam \
             {dir}; padam folder itu jika tidak diperlukan lagi."
        }
        (Lang::En, Msg::UiUninstalled) => {
            "Cari was removed from this computer. Your settings and index files stay in {dir}; \
             delete that folder if you no longer need them."
        }
        (Lang::Ms, Msg::UiOpenFolder) => "Buka folder",
        (Lang::En, Msg::UiOpenFolder) => "Open folder",
        (Lang::Ms, Msg::UiHelperExitCode) => {
            "kod keluar {code}; lihat cari-indexer-user.log dalam folder data Cari"
        }
        (Lang::En, Msg::UiHelperExitCode) => {
            "exit code {code}; see cari-indexer-user.log in Cari's data folder"
        }
        (Lang::Ms, Msg::UiHelperTimedOut) => "tiada jawapan dalam {secs} saat",
        (Lang::En, Msg::UiHelperTimedOut) => "no answer within {secs} seconds",
    }
}

/// Something that degraded loading a volume, or filtering it, without
/// stopping it. Shown with [`LoadWarning::message`]; an OS error `detail`
/// stays as the OS gave it.
///
/// Sent over the pipe in `Status`: variant order is part of the IPC wire
/// format; bump `cari_ipc::proto::PROTO_VERSION` if it changes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LoadWarning {
    /// The volume could not be opened for the `$MFT` path; it was walked.
    FastModeUnavailable { detail: String },
    /// The USN journal could not be read, so every run rescans.
    JournalUnavailable { detail: String },
    /// The root could not be listed; the saved index was kept.
    RootUnreadable { detail: String },
    /// The index could not be saved; the file keeps its older contents.
    SaveFailed { detail: String },
    /// The registry's profile list was read only in part, so top-level
    /// folders holding a profile hive are hidden as well.
    PrivacyIncomplete,
    /// The account's SID is unknown, so every user folder is hidden.
    SidUnknown,
}

impl LoadWarning {
    /// The warning in `lang`, without the volume's root.
    pub fn message(&self, lang: Lang) -> String {
        let (m, detail) = match self {
            LoadWarning::FastModeUnavailable { detail } => (Msg::WarnFastModeUnavailable, detail),
            LoadWarning::JournalUnavailable { detail } => (Msg::WarnJournalUnavailable, detail),
            LoadWarning::RootUnreadable { detail } => (Msg::WarnRootUnreadable, detail),
            LoadWarning::SaveFailed { detail } => (Msg::WarnSaveFailed, detail),
            LoadWarning::PrivacyIncomplete => return t(lang, Msg::WarnPrivacyIncomplete).into(),
            LoadWarning::SidUnknown => return t(lang, Msg::WarnSidUnknown).into(),
        };
        // One substitution into the template: braces in the detail stay.
        t(lang, m).replacen("{detail}", detail, 1)
    }
}

/// The short name of `month` (1 = January) in `lang`: "Dis" / "Dec".
/// Empty for a number outside 1..=12.
pub fn month_short(lang: Lang, month: u32) -> &'static str {
    const MS: [&str; 12] = [
        "Jan", "Feb", "Mac", "Apr", "Mei", "Jun", "Jul", "Ogo", "Sep", "Okt", "Nov", "Dis",
    ];
    const EN: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let names = match lang {
        Lang::Ms => &MS,
        Lang::En => &EN,
    };
    month
        .checked_sub(1)
        .and_then(|i| names.get(i as usize))
        .copied()
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_bm_en() {
        for (m, holes) in [
            (Msg::UninstallNeedsAdmin, &[][..]),
            (Msg::UninstallDone, &["{dir}"][..]),
            (Msg::AutostartUnsafeDir, &["{dir}"][..]),
            (Msg::AutostartNotElevated, &[][..]),
            (Msg::UninstallDoneAtReboot, &["{dir}"][..]),
            (Msg::UninstallTaskUnknown, &["{detail}"][..]),
            (Msg::AutostartInstallFailed, &["{path}", "{detail}"][..]),
            (Msg::AutostartSourceNotFile, &["{path}"][..]),
            (Msg::AutostartSourceTooLarge, &["{path}", "{max}"][..]),
            (Msg::AutostartSourceNotImage, &["{path}"][..]),
            (Msg::AutostartNoFolder, &["{path}"][..]),
            (Msg::AutostartNoUser, &["{detail}"][..]),
            (Msg::AutostartStateNotReset, &["{path}", "{detail}"][..]),
            (Msg::StopNotCari, &["{detail}"][..]),
            (Msg::StopOtherVersion, &[][..]),
            (Msg::StopRefused, &["{detail}"][..]),
            (Msg::StopNoAnswer, &["{detail}"][..]),
            (Msg::StopPipe, &["{detail}"][..]),
            (Msg::UiUpdated, &["{version}"][..]),
            (Msg::UiAutostartNeedsAdmin, &[][..]),
            (Msg::UiUninstall, &[][..]),
            (Msg::UiUninstallConfirm, &[][..]),
            (Msg::UiAutostartOn, &[][..]),
            (Msg::UiAutostartOff, &[][..]),
            (Msg::UiAutostartFailed, &["{detail}"][..]),
            (Msg::UiUninstallFailed, &["{detail}"][..]),
            (Msg::UiUninstalled, &["{dir}"][..]),
            (Msg::UiOpenFolder, &[][..]),
            (Msg::UiHelperExitCode, &["{code}"][..]),
            (Msg::UiHelperTimedOut, &["{secs}"][..]),
        ] {
            let (ms, en) = (t(Lang::Ms, m), t(Lang::En, m));
            assert!(!ms.is_empty() && !en.is_empty(), "{m:?}");
            assert_ne!(ms, en, "{m:?}");
            for text in [ms, en] {
                assert_eq!(text.matches('{').count(), holes.len(), "{text}");
                for hole in holes {
                    assert_eq!(text.matches(hole).count(), 1, "{text}");
                }
            }
        }
        assert!(t(Lang::En, Msg::UninstallNeedsAdmin).contains("cari buang"));
        assert!(t(Lang::Ms, Msg::UninstallNeedsAdmin).contains("cari buang"));
        // F21: the user learns the Run entry comes back until the task goes.
        assert!(t(Lang::En, Msg::UninstallNeedsAdmin).contains("adds it again"));
        // F22: exactly the spec's notice.
        assert_eq!(t(Lang::Ms, Msg::UiUpdated), "Dikemas kini ke {version}");
        assert_eq!(t(Lang::En, Msg::UiUpdated), "Updated to {version}");
        assert_eq!(
            t(Lang::Ms, Msg::UiUninstall),
            "Buang Cari dari komputer ini"
        );
        assert_eq!(
            t(Lang::En, Msg::UiUninstall),
            "Remove Cari from this computer"
        );
    }

    #[test]
    fn load_warning_messages_bm_en() {
        let detail = "Access is denied. (os error 5) {detail}";
        let all = [
            LoadWarning::FastModeUnavailable {
                detail: detail.into(),
            },
            LoadWarning::JournalUnavailable {
                detail: detail.into(),
            },
            LoadWarning::RootUnreadable {
                detail: detail.into(),
            },
            LoadWarning::SaveFailed {
                detail: detail.into(),
            },
            LoadWarning::PrivacyIncomplete,
            LoadWarning::SidUnknown,
        ];
        for w in &all {
            let (ms, en) = (w.message(Lang::Ms), w.message(Lang::En));
            assert!(!ms.is_empty() && !en.is_empty(), "{w:?}");
            assert_ne!(ms, en, "{w:?}");
            for text in [&ms, &en] {
                if matches!(w, LoadWarning::PrivacyIncomplete | LoadWarning::SidUnknown) {
                    assert!(!text.contains('{'), "{text}");
                } else {
                    // The OS detail is kept as given, braces and all, once.
                    assert_eq!(text.matches(detail).count(), 1, "{text}");
                }
            }
        }
        let journal = LoadWarning::JournalUnavailable { detail: "x".into() };
        assert_eq!(
            journal.message(Lang::En),
            "USN journal unavailable (x); every run will rescan"
        );
        assert_eq!(
            journal.message(Lang::Ms),
            "jurnal USN tidak tersedia (x); setiap larian akan mengimbas semula"
        );
    }
}
