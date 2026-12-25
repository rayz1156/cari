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
/// `{mode}`, `{shown}`, `{indexed}`), which the caller substitutes.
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
    /// The registry's profile list was read only in part.
    WarnProfilesIncomplete,
    /// The current account's SID is unknown, so every user folder is hidden.
    WarnUnknownUser,
    /// Placeholder text of the search window's search box.
    UiSearchHint,
    /// First line of `status` when the indexer answered: `{mode}` is
    /// [`Msg::ModeFast`] or [`Msg::ModeSlow`].
    IndexerRunning,
    /// First line of `status` when no indexer answered.
    IndexerNotRunning,
    /// `indeks-semula` handed to the running indexer.
    ReindexStarted,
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
        (Lang::Ms, Msg::ErrUnknownField) => "Medan tidak dikenali pada kedudukan {pos}: \"{detail}\"",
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
        (Lang::Ms, Msg::WarnProfilesIncomplete) => {
            "Amaran: senarai profil pengguna tidak dapat dibaca sepenuhnya; profil yang disimpan di luar folder Users mungkin tidak disembunyikan"
        }
        (Lang::En, Msg::WarnProfilesIncomplete) => {
            "Warning: the list of user profiles could not be read in full; profiles kept outside the Users folder may not be hidden"
        }
        (Lang::Ms, Msg::WarnUnknownUser) => {
            "Amaran: akaun semasa tidak dapat dikenal pasti; semua folder pengguna disembunyikan"
        }
        (Lang::En, Msg::WarnUnknownUser) => {
            "Warning: the current account could not be identified; every user folder is hidden"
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
    }
}
