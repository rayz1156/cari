//! Tokenizer for the query language. Positions are char offsets (0-based).

use super::{ParseError, ParseErrorKind};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Tok {
    /// A bare or quoted word. Quotes are stripped; `glob` is true when an unquoted
    /// `*` or `?` was seen; `prefix_ok` is false when the word starts with a quote
    /// (so `"ext:pdf"` is a literal phrase, not a field).
    Word {
        text: String,
        glob: bool,
        prefix_ok: bool,
    },
    /// `/body/`
    Regex(String),
    Bang,
    Pipe,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Token {
    pub pos: usize,
    pub tok: Tok,
}

pub(super) fn lex(input: &str) -> Result<Vec<Token>, ParseError> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        match c {
            '|' => {
                out.push(Token {
                    pos: start,
                    tok: Tok::Pipe,
                });
                i += 1;
            }
            '!' => {
                out.push(Token {
                    pos: start,
                    tok: Tok::Bang,
                });
                i += 1;
            }
            _ => {
                if c == '/'
                    && let Some((body, next)) = try_regex(&chars, i)
                {
                    out.push(Token {
                        pos: start,
                        tok: Tok::Regex(body),
                    });
                    i = next;
                    continue;
                }
                let mut text = String::new();
                let mut glob = false;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch.is_whitespace() || ch == '|' {
                        break;
                    }
                    if ch == '"' {
                        let open = i;
                        i += 1;
                        let mut closed = false;
                        while i < chars.len() {
                            if chars[i] == '"' {
                                closed = true;
                                i += 1;
                                break;
                            }
                            text.push(chars[i]);
                            i += 1;
                        }
                        if !closed {
                            return Err(ParseError {
                                pos: open,
                                kind: ParseErrorKind::UnclosedQuote,
                            });
                        }
                        continue;
                    }
                    if ch == '*' || ch == '?' {
                        glob = true;
                    }
                    text.push(ch);
                    i += 1;
                }
                out.push(Token {
                    pos: start,
                    tok: Tok::Word {
                        text,
                        glob,
                        prefix_ok: c != '"',
                    },
                });
            }
        }
    }
    Ok(out)
}

/// `/body/` followed by whitespace, `|` or end. Returns the body and the next index.
fn try_regex(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut j = start + 1;
    while j < chars.len() {
        if chars[j] == '/' && chars[j - 1] != '\\' {
            if j == start + 1 {
                return None; // empty body: `//` is a plain word
            }
            let after = chars.get(j + 1);
            if after.is_none_or(|a| a.is_whitespace() || *a == '|') {
                return Some((chars[start + 1..j].iter().collect(), j + 1));
            }
            return None;
        }
        j += 1;
    }
    None
}
