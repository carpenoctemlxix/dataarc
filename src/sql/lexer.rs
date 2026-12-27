//! Splits SQL text into tokens.

use crate::util::*;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    /// Bare word: keyword or identifier.
    Word(String),
    /// "quoted", [bracketed] or `backticked` identifier.
    Quoted(String),
    Num(String),
    Str(String),
    Op(&'static str),
    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub pos: usize,
    pub end: usize,
}

const OPS: [&str; 23] = [
    "<>", "!=", "<=", ">=", "||", "::", "(", ")", ",", ";", ".", "+", "-", "*", "/", "%", "=", "<", ">", "[", "]", "{", "}",
];

pub fn syntax<T>(pos: usize, msg: impl Into<String>) -> Result<T> {
    Err(Error { kind: ErrKind::Syntax, msg: msg.into(), pos: Some(pos) })
}

pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || c == '#' || c == '@'
}

pub fn lex(s: &str) -> Result<Vec<Token>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = s[i..].chars().next().unwrap();
        let start = i;
        if c.is_whitespace() || c == '\u{feff}' {
            i += c.len_utf8();
            continue;
        }
        if s[i..].starts_with("--") {
            i = s[i..].find('\n').map_or(b.len(), |n| i + n);
            continue;
        }
        if s[i..].starts_with("/*") {
            let mut depth = 1;
            i += 2;
            while depth > 0 {
                if i >= b.len() {
                    return syntax(start, "comment is not closed");
                }
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let tok = if c == '\'' || ((c == 'N' || c == 'n') && b.get(i + 1) == Some(&b'\'')) {
            i += if c == '\'' { 1 } else { 2 };
            let (t, e) = quoted(s, i, '\'', start)?;
            i = e;
            Tok::Str(t)
        } else if c == '"' || c == '`' || c == '[' {
            let (t, e) = quoted(s, i + 1, if c == '[' { ']' } else { c }, start)?;
            i = e;
            if t.is_empty() || t.chars().any(|c| c.is_control()) {
                return syntax(start, "invalid quoted name");
            }
            Tok::Quoted(t)
        } else if c.is_ascii_digit() || (c == '.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            if i < b.len() && (b[i] | 32) == b'e' {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            if s[i..].chars().next().is_some_and(is_word_char) {
                return syntax(start, "invalid number");
            }
            Tok::Num(s[start..i].to_string())
        } else if is_word_char(c) {
            while let Some(c) = s[i..].chars().next().filter(|c| is_word_char(*c)) {
                i += c.len_utf8();
            }
            Tok::Word(s[start..i].to_string())
        } else if let Some(op) = OPS.iter().find(|o| s[i..].starts_with(**o)) {
            i += op.len();
            Tok::Op(if *op == "!=" { "<>" } else { op })
        } else {
            return syntax(start, format!("unexpected character '{c}'"));
        };
        out.push(Token { tok, pos: start, end: i });
    }
    out.push(Token { tok: Tok::Eof, pos: b.len(), end: b.len() });
    Ok(out)
}

/// Reads up to the closing quote. A doubled quote stands for itself.
fn quoted(s: &str, mut i: usize, close: char, start: usize) -> Result<(String, usize)> {
    let mut t = String::new();
    loop {
        let Some(n) = s[i..].find(close) else { return syntax(start, format!("missing closing {close}")) };
        t.push_str(&s[i..i + n]);
        i += n + 1;
        if !s[i..].starts_with(close) {
            return Ok((t, i));
        }
        t.push(close);
        i += 1;
    }
}
