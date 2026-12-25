//! Query language: types, parser entry point and error messages.
//!
//! Positions in [`ParseError`] are 0-based char offsets into the input; messages
//! show them 1-based.

mod lexer;
mod values;

use chrono::{DateTime, Local};
use regex::{Regex, RegexBuilder};

use crate::i18n::{Lang, Msg, t};
use lexer::{Tok, Token, lex};
pub use values::local_to_filetime;

#[derive(Debug, Clone)]
pub struct Query {
    /// `None` is an empty query, which matches nothing.
    pub root: Option<Node>,
}

#[derive(Debug, Clone)]
pub enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Term(Term),
}

#[derive(Debug, Clone)]
pub enum Term {
    /// Lowercased substring; matched against the name, or the full path if `in_path`.
    Text {
        needle: String,
        in_path: bool,
    },
    /// Wildcard (`*`, `?`) anchored to the whole name (or path), case-insensitive.
    /// `literal` is the longest ASCII run between wildcards, lowercased (empty
    /// if none); `search` uses it to skip names that cannot match.
    Wild {
        re: Regex,
        literal: String,
        in_path: bool,
    },
    /// `/.../`, case-insensitive.
    Regex {
        re: Regex,
        in_path: bool,
    },
    /// Lowercase extensions without the dot.
    Ext(Vec<String>),
    Size(Cmp<u64>),
    Modified(TimeRange),
    Created(TimeRange),
    Kind(EntryKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmp<T> {
    Lt(T),
    Le(T),
    Gt(T),
    Ge(T),
    Eq(T),
    Between(T, T),
}

/// FILETIME, half-open `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    pub start: i64,
    pub end: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub pos: usize,
    pub kind: ParseErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseErrorKind {
    UnclosedQuote,
    BadRegex(String),
    BadSize(String),
    BadDate(String),
    UnknownField(String),
    Dangling,
    /// Input too long or nested too deeply.
    TooComplex,
}

impl ParseError {
    /// Human-readable, localized message.
    pub fn message(&self, lang: Lang) -> String {
        let (msg, detail) = match &self.kind {
            ParseErrorKind::UnclosedQuote => (Msg::ErrUnclosedQuote, ""),
            ParseErrorKind::BadRegex(d) => (Msg::ErrBadRegex, d.as_str()),
            ParseErrorKind::BadSize(d) => (Msg::ErrBadSize, d.as_str()),
            ParseErrorKind::BadDate(d) => (Msg::ErrBadDate, d.as_str()),
            ParseErrorKind::UnknownField(d) => (Msg::ErrUnknownField, d.as_str()),
            ParseErrorKind::Dangling => (Msg::ErrDangling, ""),
            ParseErrorKind::TooComplex => (Msg::ErrTooComplex, ""),
        };
        t(lang, msg)
            .replace("{pos}", &(self.pos + 1).to_string())
            .replace("{detail}", detail)
    }
}

const MAX_INPUT_CHARS: usize = 4096;
const MAX_DEPTH: usize = 64;

/// Parse `input` into a [`Query`]. `now` anchors the date keywords.
pub fn parse(input: &str, now: DateTime<Local>) -> Result<Query, ParseError> {
    if input.chars().count() > MAX_INPUT_CHARS {
        return Err(ParseError {
            pos: 0,
            kind: ParseErrorKind::TooComplex,
        });
    }
    let tokens = lex(input)?;
    let mut p = Parser {
        tokens,
        idx: 0,
        now,
        depth: 0,
    };
    let mut items = Vec::new();
    while p.idx < p.tokens.len() {
        if let Some(n) = p.or_group()? {
            items.push(n);
        }
    }
    Ok(Query {
        root: collapse(items, Node::And),
    })
}

fn collapse(mut items: Vec<Node>, wrap: fn(Vec<Node>) -> Node) -> Option<Node> {
    match items.len() {
        0 => None,
        1 => items.pop(),
        _ => Some(wrap(items)),
    }
}

struct Parser {
    tokens: Vec<Token>,
    idx: usize,
    now: DateTime<Local>,
    /// Nesting of `path:` chains; bounded by `MAX_DEPTH`.
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.idx)
    }

    /// `unary ('|' unary)*`
    fn or_group(&mut self) -> Result<Option<Node>, ParseError> {
        let mut items = Vec::new();
        items.extend(self.unary()?);
        while let Some(Token {
            pos,
            tok: Tok::Pipe,
        }) = self.peek().cloned()
        {
            self.idx += 1;
            if self.peek().is_none() {
                return Err(dangling(pos));
            }
            items.extend(self.unary()?);
        }
        Ok(collapse(items, Node::Or))
    }

    /// `'!' unary | term`. `None` means an empty term (`""`), which is dropped.
    fn unary(&mut self) -> Result<Option<Node>, ParseError> {
        // Fold consecutive `!` iteratively: an even count cancels out.
        let mut bangs = 0usize;
        let mut last_bang = 0;
        while let Some(Token {
            pos,
            tok: Tok::Bang,
        }) = self.peek()
        {
            last_bang = *pos;
            bangs += 1;
            self.idx += 1;
        }
        if bangs > 0 && matches!(self.peek(), None | Some(Token { tok: Tok::Pipe, .. })) {
            return Err(dangling(last_bang));
        }
        let node = self.operand()?;
        Ok(match node {
            Some(n) if bangs % 2 == 1 => Some(Node::Not(Box::new(n))),
            other => other,
        })
    }

    /// A single non-`!` token.
    fn operand(&mut self) -> Result<Option<Node>, ParseError> {
        let Some(token) = self.peek().cloned() else {
            return Err(dangling(self.tokens.last().map_or(0, |t| t.pos)));
        };
        self.idx += 1;
        match token.tok {
            Tok::Pipe | Tok::Bang => Err(dangling(token.pos)),
            Tok::Regex(body) => {
                let re = build_regex(&body, token.pos, false)?;
                Ok(Some(Node::Term(Term::Regex { re, in_path: false })))
            }
            Tok::Word {
                text,
                glob,
                prefix_ok,
            } => self.word(token.pos, &text, glob, prefix_ok),
        }
    }

    fn word(
        &mut self,
        pos: usize,
        text: &str,
        glob: bool,
        prefix_ok: bool,
    ) -> Result<Option<Node>, ParseError> {
        if prefix_ok
            && let Some((name, value)) = text.split_once(':')
            && let Some(node) = self.field(pos, &name.to_lowercase(), value, glob)?
        {
            return Ok(node);
        }
        text_term(pos, text, glob, false)
    }

    /// `Ok(None)` means `name` is not a field (plain text); `Ok(Some(x))` is the
    /// field's result.
    fn field(
        &mut self,
        pos: usize,
        name: &str,
        value: &str,
        glob: bool,
    ) -> Result<Option<Option<Node>>, ParseError> {
        let term = |t: Term| Ok(Some(Some(Node::Term(t))));
        match name {
            "ext" | "jenis" => {
                let exts: Vec<String> = value
                    .split(';')
                    .map(|e| e.trim().trim_start_matches('.').to_lowercase())
                    .filter(|e| !e.is_empty())
                    .collect();
                if exts.is_empty() {
                    return Err(dangling(pos));
                }
                term(Term::Ext(exts))
            }
            "size" | "saiz" => match values::parse_size(value) {
                Some(c) => term(Term::Size(c)),
                None => Err(ParseError {
                    pos,
                    kind: ParseErrorKind::BadSize(value.to_string()),
                }),
            },
            "modified" | "dm" | "ubah" | "created" | "dc" | "cipta" => {
                let Some(r) = values::parse_time_range(value, self.now) else {
                    return Err(ParseError {
                        pos,
                        kind: ParseErrorKind::BadDate(value.to_string()),
                    });
                };
                if matches!(name, "modified" | "dm" | "ubah") {
                    term(Term::Modified(r))
                } else {
                    term(Term::Created(r))
                }
            }
            "path" | "laluan" => {
                if value.is_empty() {
                    // Applies to the following term.
                    if self.peek().is_none() {
                        return Err(dangling(pos));
                    }
                    if self.depth >= MAX_DEPTH {
                        return Err(ParseError {
                            pos,
                            kind: ParseErrorKind::TooComplex,
                        });
                    }
                    self.depth += 1;
                    let next = self.unary();
                    self.depth -= 1;
                    let mut next = next?;
                    if let Some(n) = next.as_mut() {
                        set_in_path(n);
                    }
                    Ok(Some(next))
                } else {
                    Ok(Some(text_term(pos, value, glob, true)?))
                }
            }
            "folder" | "file" | "fail" => {
                let kind = if name == "folder" {
                    EntryKind::Folder
                } else {
                    EntryKind::File
                };
                let kind_node = Node::Term(Term::Kind(kind));
                if value.is_empty() {
                    return Ok(Some(Some(kind_node)));
                }
                let mut items = vec![kind_node];
                items.extend(text_term(pos, value, glob, false)?);
                Ok(Some(collapse(items, Node::And)))
            }
            _ => {
                let looks_like_field =
                    name.len() >= 2 && name.chars().all(|c| c.is_ascii_alphabetic());
                if looks_like_field {
                    Err(ParseError {
                        pos,
                        kind: ParseErrorKind::UnknownField(name.to_string()),
                    })
                } else {
                    Ok(None) // e.g. a drive letter `c:\`
                }
            }
        }
    }
}

fn dangling(pos: usize) -> ParseError {
    ParseError {
        pos,
        kind: ParseErrorKind::Dangling,
    }
}

fn set_in_path(n: &mut Node) {
    match n {
        Node::And(v) | Node::Or(v) => v.iter_mut().for_each(set_in_path),
        Node::Not(inner) => set_in_path(inner),
        Node::Term(Term::Text { in_path, .. })
        | Node::Term(Term::Wild { in_path, .. })
        | Node::Term(Term::Regex { in_path, .. }) => *in_path = true,
        Node::Term(_) => {}
    }
}

fn build_regex(pattern: &str, pos: usize, anchored_wild: bool) -> Result<Regex, ParseError> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .dot_matches_new_line(anchored_wild)
        .build()
        .map_err(|e| ParseError {
            pos,
            kind: ParseErrorKind::BadRegex(
                e.to_string().lines().next().unwrap_or_default().to_string(),
            ),
        })
}

/// The longest run of ASCII characters free of `*` and `?`, lowercased.
/// Non-ASCII characters end a run because the regex folds case differently
/// from `str::to_lowercase` for some of them.
fn longest_literal(glob: &str) -> String {
    glob.split(|c: char| c == '*' || c == '?' || !c.is_ascii())
        .max_by_key(|run| run.len())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// A Text or Wild term. Empty text yields no term. A `\` in the text, or
/// `force_path`, sets `in_path`.
fn text_term(
    pos: usize,
    text: &str,
    glob: bool,
    force_path: bool,
) -> Result<Option<Node>, ParseError> {
    if text.is_empty() {
        return Ok(None);
    }
    let in_path = force_path || text.contains('\\');
    if glob {
        let mut pat = String::from("^");
        for c in text.chars() {
            match c {
                '*' => pat.push_str(".*"),
                '?' => pat.push('.'),
                c => pat.push_str(&regex::escape(&c.to_string())),
            }
        }
        pat.push('$');
        let re = build_regex(&pat, pos, true)?;
        let literal = longest_literal(text);
        Ok(Some(Node::Term(Term::Wild {
            re,
            literal,
            in_path,
        })))
    } else {
        Ok(Some(Node::Term(Term::Text {
            needle: text.to_lowercase(),
            in_path,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, TimeZone};

    fn now() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 24, 10, 0, 0)
            .single()
            .unwrap()
    }
    fn p(s: &str) -> Query {
        parse(s, now()).unwrap()
    }
    fn filetime_local(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        local_to_filetime(
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, min, 0)
                .unwrap(),
        )
    }
    fn kind(s: &str) -> ParseErrorKind {
        parse(s, now()).unwrap_err().kind
    }

    #[test]
    fn empty_is_none() {
        assert!(p("   ").root.is_none());
    }
    #[test]
    fn and_or_precedence() {
        assert!(
            matches!(p("a b|c").root, Some(Node::And(ref v)) if v.len()==2 && matches!(v[1], Node::Or(_)))
        );
    }
    #[test]
    fn not_and_phrase() {
        assert!(matches!(p("!\"laporan akhir\"").root, Some(Node::Not(_))));
    }
    #[test]
    fn wildcard_literal_is_longest_ascii_run() {
        for (query, want) in [
            ("*LaP*", "lap"),
            ("a?bcd*ef", "bcd"),
            ("*.pdf", ".pdf"),
            ("café-menu*", "-menu"),
            ("*?*", ""),
        ] {
            let Some(Node::Term(Term::Wild { literal, .. })) = p(query).root else {
                panic!("{query}")
            };
            assert_eq!(literal, want, "{query}");
        }
    }
    #[test]
    fn wildcard_anchored() {
        let Some(Node::Term(Term::Wild { re, .. })) = p("*.pdf").root else {
            panic!()
        };
        assert!(re.is_match("a.pdf"));
        assert!(!re.is_match("a.pdf.bak"));
    }
    #[test]
    fn ext_list_aliases() {
        assert!(
            matches!(p("jenis:PDF;.docx").root, Some(Node::Term(Term::Ext(ref v))) if v==&["pdf","docx"])
        );
    }
    #[test]
    fn size_units_and_range() {
        assert!(matches!(
            p("size:>100mb").root,
            Some(Node::Term(Term::Size(Cmp::Gt(104857600))))
        ));
        assert!(matches!(
            p("saiz:1kb..2kb").root,
            Some(Node::Term(Term::Size(Cmp::Between(1024, 2048))))
        ));
    }
    #[test]
    fn date_keywords() {
        let Some(Node::Term(Term::Modified(r))) = p("ubah:hari-ini").root else {
            panic!()
        };
        assert_eq!(r.end - r.start, 864_000_000_000); // 24h in FILETIME ticks
        let Some(Node::Term(Term::Modified(w))) = p("dm:minggu-ini").root else {
            panic!()
        };
        assert_eq!(w.start, filetime_local(2026, 12, 21, 0, 0)); // Monday
    }
    #[test]
    fn path_flag() {
        assert!(
            matches!(p(r"downloads\ laporan").root, Some(Node::And(ref v)) if matches!(v[0], Node::Term(Term::Text{in_path:true,..})))
        );
    }
    #[test]
    fn errors() {
        assert!(matches!(
            parse("\"abc", now()).unwrap_err().kind,
            ParseErrorKind::UnclosedQuote
        ));
        assert!(matches!(
            parse("/[a/", now()).unwrap_err().kind,
            ParseErrorKind::BadRegex(_)
        ));
        assert!(matches!(
            parse("size:>abc", now()).unwrap_err().kind,
            ParseErrorKind::BadSize(_)
        ));
        assert!(matches!(
            parse("dm:2026-13", now()).unwrap_err().kind,
            ParseErrorKind::BadDate(_)
        ));
        assert!(
            !parse("size:>abc", now())
                .unwrap_err()
                .message(Lang::Ms)
                .is_empty()
        );
    }

    #[test]
    fn dangling_cases() {
        assert_eq!(kind("a|"), ParseErrorKind::Dangling);
        assert_eq!(kind("|a"), ParseErrorKind::Dangling);
        assert_eq!(kind("a||b"), ParseErrorKind::Dangling);
        assert_eq!(kind("!"), ParseErrorKind::Dangling);
        assert_eq!(kind("a !"), ParseErrorKind::Dangling);
        assert_eq!(kind("ext:"), ParseErrorKind::Dangling);
        assert_eq!(kind("ext:;"), ParseErrorKind::Dangling);
        assert_eq!(kind("path:"), ParseErrorKind::Dangling);
    }
    #[test]
    fn empty_quotes_is_no_term() {
        assert!(p("\"\"").root.is_none());
        assert!(matches!(
            p("a \"\"").root,
            Some(Node::Term(Term::Text { .. }))
        ));
    }
    #[test]
    fn unknown_field_and_drive_letter() {
        assert_eq!(kind("foo:bar"), ParseErrorKind::UnknownField("foo".into()));
        assert!(matches!(
            p(r"c:\users").root,
            Some(Node::Term(Term::Text { in_path: true, .. }))
        ));
    }
    #[test]
    fn needles_lowercased_unicode() {
        let Some(Node::Term(Term::Text { needle, .. })) =
            p("LAPORAN École").root.map(|n| match n {
                Node::And(mut v) => v.remove(1),
                n => n,
            })
        else {
            panic!()
        };
        assert_eq!(needle, "école");
    }
    #[test]
    fn path_prefix_applies_to_next_term() {
        assert!(matches!(
            p("path:docs").root,
            Some(Node::Term(Term::Text { in_path: true, .. }))
        ));
        assert!(
            matches!(p("laluan: \"my docs\"").root, Some(Node::Term(Term::Text{in_path:true,ref needle})) if needle=="my docs")
        );
    }
    #[test]
    fn kinds() {
        assert!(matches!(
            p("folder:").root,
            Some(Node::Term(Term::Kind(EntryKind::Folder)))
        ));
        assert!(matches!(
            p("fail:").root,
            Some(Node::Term(Term::Kind(EntryKind::File)))
        ));
        assert!(matches!(p("folder:src").root, Some(Node::And(ref v)) if v.len()==2));
    }
    #[test]
    fn regex_term() {
        let Some(Node::Term(Term::Regex { re, .. })) = p("/^img_\\d+\\.jpe?g$/").root else {
            panic!()
        };
        assert!(re.is_match("IMG_12.JPG"));
        assert!(matches!(
            p("/usr/bin").root,
            Some(Node::Term(Term::Text { .. }))
        ));
    }
    #[test]
    fn reversed_date_range_is_ordered() {
        let Some(Node::Term(Term::Modified(r))) = p("dm:2026-02..2026-01").root else {
            panic!()
        };
        assert_eq!(
            (r.start, r.end),
            (
                filetime_local(2026, 1, 1, 0, 0),
                filetime_local(2026, 3, 1, 0, 0)
            )
        );
    }
    #[test]
    fn bad_regex_message_is_one_line() {
        let ParseErrorKind::BadRegex(d) = kind("/[a/") else {
            panic!()
        };
        assert!(!d.contains('\n') && !d.is_empty());
    }
    #[test]
    fn bang_folding() {
        assert!(matches!(p("!!x").root, Some(Node::Term(Term::Text { .. }))));
        assert!(matches!(p("!!!x").root, Some(Node::Not(_))));
        assert_eq!(kind("!!"), ParseErrorKind::Dangling);
    }
    #[test]
    fn never_panics() {
        let cases: Vec<String> = vec![
            "日本 😀 ÉCOLE".into(),
            "/".into(),
            "//".into(),
            "size:".into(),
            "..".into(),
            "size:..".into(),
            "dm:..".into(),
            "size:99999999999tb".into(),
            "\"".into(),
            "|".into(),
            "!".into(),
            "a||b".into(),
            "!!!!x".into(),
            "!".repeat(4000) + "x",
            "!".repeat(10_000) + "x",
            "path: ".repeat(600),
            "path: ".repeat(5_000),
            "path:!".repeat(600) + "x",
            "a".repeat(10_000),
            "(".repeat(100),
            "dm:>..".into(),
            "size:>..1".into(),
        ];
        for c in &cases {
            if let Err(e) = parse(c, now()) {
                let _ = e.message(Lang::En);
                let _ = e.message(Lang::Ms);
            }
        }
        assert_eq!(kind(&"!".repeat(10_000)), ParseErrorKind::TooComplex);
        assert_eq!(kind(&"path: ".repeat(5_000)), ParseErrorKind::TooComplex);
        assert_eq!(kind(&"path: ".repeat(600)), ParseErrorKind::TooComplex);
        assert!(parse(&("!".repeat(4000) + "x"), now()).is_ok());
    }
    #[test]
    fn date_forms() {
        let Some(Node::Term(Term::Modified(r))) = p("dm:2026-02").root else {
            panic!()
        };
        assert_eq!(r.start, filetime_local(2026, 2, 1, 0, 0));
        assert_eq!(r.end, filetime_local(2026, 3, 1, 0, 0));
        let Some(Node::Term(Term::Created(r))) = p("dc:>=2025").root else {
            panic!()
        };
        assert_eq!(r.start, filetime_local(2025, 1, 1, 0, 0));
        let Some(Node::Term(Term::Modified(r))) = p("dm:2026-01-05..2026-01-06").root else {
            panic!()
        };
        assert_eq!(
            (r.start, r.end),
            (
                filetime_local(2026, 1, 5, 0, 0),
                filetime_local(2026, 1, 7, 0, 0)
            )
        );
        assert!(matches!(kind("dm:2026-02-30"), ParseErrorKind::BadDate(_)));
        assert!(matches!(kind("dm:soon"), ParseErrorKind::BadDate(_)));
    }
    #[test]
    fn quoted_field_is_literal_and_glob_in_quotes_is_literal() {
        assert!(matches!(
            p("\"ext:pdf\"").root,
            Some(Node::Term(Term::Text { .. }))
        ));
        assert!(matches!(
            p("\"a*b\"").root,
            Some(Node::Term(Term::Text { .. }))
        ));
    }
    #[test]
    fn messages_bilingual_with_position() {
        let e = parse("ab \"cd", now()).unwrap_err();
        assert_eq!(e.message(Lang::En), "Unclosed quote at position 4");
        assert_eq!(
            e.message(Lang::Ms),
            "Tanda petikan tidak ditutup pada kedudukan 4"
        );
        let e = parse("size:>abc", now()).unwrap_err();
        assert!(e.message(Lang::En).contains("abc") && e.message(Lang::Ms).contains("Saiz"));
    }
}
