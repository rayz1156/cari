//! Bilingual (Bahasa Melayu / English) user-facing text.

/// Display language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ms,
    En,
}

/// Message identifiers. Templates may contain `{pos}` and `{detail}` placeholders,
/// which the caller substitutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    ErrUnclosedQuote,
    ErrBadRegex,
    ErrBadSize,
    ErrBadDate,
    ErrUnknownField,
    ErrDangling,
    ErrTooComplex,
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
    }
}
