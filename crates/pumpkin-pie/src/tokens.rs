//! Scanning and substituting `%placeholder%` tokens.
//!
//! Matches Java PlaceholderAPI: a token is a percent sign, an identifier, and
//! another percent sign. A token may carry one argument after a colon, so
//! `%player_has_permission:some.node%` is one token. Anything that does not fit
//! that shape is left alone, and there is no escape for a literal percent sign.

use std::collections::{HashMap, HashSet};

/// A placeholder occurrence found in a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The identifier between the percent signs, as written.
    pub id: String,
    /// The argument after the first colon, if the token carried one.
    pub argument: Option<String>,
}

impl Token {
    /// The token as it appears in the source text, used when a token cannot be
    /// resolved and has to be put back.
    #[must_use]
    pub fn source(&self) -> String {
        match &self.argument {
            Some(argument) => format!("%{}:{}%", self.id, argument),
            None => format!("%{}%", self.id),
        }
    }
}

const MARKER: u8 = b'%';

fn is_id_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic()
}

fn is_id_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_arg_char(byte: u8) -> bool {
    is_id_char(byte) || matches!(byte, b'.' | b'-' | b':' | b'/')
}

/// Reads the token starting at `start`, returning borrowed slices and the index
/// after it.
///
/// Scanning stops on any non-ASCII byte, and no byte of a multi-byte character
/// is ASCII, so every index this returns lands on a character boundary.
fn scan_raw(text: &str, start: usize) -> Option<(&str, Option<&str>, usize)> {
    let bytes = text.as_bytes();
    let mut index = start + 1;
    if index >= bytes.len() || !is_id_start(bytes[index]) {
        return None;
    }
    let id_start = index;
    while index < bytes.len() && is_id_char(bytes[index]) {
        index += 1;
    }
    let id_end = index;

    let mut arg_range = None;
    if index < bytes.len() && bytes[index] == b':' {
        index += 1;
        let arg_start = index;
        while index < bytes.len() && is_arg_char(bytes[index]) {
            index += 1;
        }
        arg_range = Some((arg_start, index));
    }

    if index >= bytes.len() || bytes[index] != MARKER {
        return None;
    }
    let id = &text[id_start..id_end];
    let argument = arg_range.map(|(arg_start, arg_end)| &text[arg_start..arg_end]);
    Some((id, argument, index + 1))
}

/// Returns every placeholder in `text`, in order and without duplicates.
#[must_use]
pub fn find(text: &str) -> Vec<Token> {
    let bytes = text.as_bytes();
    if !bytes.contains(&MARKER) {
        return Vec::new();
    }
    let mut found: Vec<Token> = Vec::new();
    let mut seen: HashSet<(&str, Option<&str>)> = HashSet::new();
    let mut index = 0;

    while let Some(offset) = bytes[index..].iter().position(|&b| b == MARKER) {
        index += offset;
        let Some((id, argument, next)) = scan_raw(text, index) else {
            index += 1;
            continue;
        };
        if seen.insert((id, argument)) {
            found.push(Token {
                id: id.to_owned(),
                argument: argument.map(str::to_owned),
            });
        }
        index = next;
    }

    found
}

/// The result of [`substitute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substituted {
    /// The text with every resolvable placeholder replaced.
    pub text: String,
    /// Ids that could not be resolved, in the order they first appear.
    pub unresolved: Vec<String>,
}

/// Replaces every placeholder in `text` with what `resolve` returns for it.
///
/// A resolver returning `None` means the placeholder is unknown, and the token
/// is put back exactly as it was written. The same placeholder is only offered
/// to the resolver once, so a line that repeats it still costs one lookup.
pub fn substitute(
    text: &str,
    resolve: impl FnMut(&str, Option<&str>) -> Option<String>,
) -> Substituted {
    try_substitute(text, usize::MAX, resolve).expect("unlimited substitution")
}

/// The substituted text exceeds its byte limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputTooLarge;

/// Substitutes without allowing the resulting text to exceed `max_bytes`.
pub fn try_substitute(
    text: &str,
    max_bytes: usize,
    mut resolve: impl FnMut(&str, Option<&str>) -> Option<String>,
) -> Result<Substituted, OutputTooLarge> {
    let bytes = text.as_bytes();
    if !bytes.contains(&MARKER) {
        if text.len() > max_bytes {
            return Err(OutputTooLarge);
        }
        return Ok(Substituted {
            text: text.to_owned(),
            unresolved: Vec::new(),
        });
    }

    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut unresolved: Vec<String> = Vec::new();
    let mut memo = TokenMemo::Empty;
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] != MARKER {
            let start = index;
            match bytes[index..].iter().position(|&b| b == MARKER) {
                Some(offset) => index += offset,
                None => index = bytes.len(),
            }
            append(&mut out, &text[start..index], max_bytes)?;
            continue;
        }
        let token_start = index;
        let Some((id, argument, next)) = scan_raw(text, token_start) else {
            append(&mut out, "%", max_bytes)?;
            index += 1;
            continue;
        };
        index = next;

        let key = (id, argument);
        if let Some(cached) = memo.get(key) {
            emit_token(
                &mut out,
                &mut unresolved,
                id,
                &text[token_start..next],
                cached,
                max_bytes,
            )?;
        } else {
            let value = resolve(id, argument);
            emit_token(
                &mut out,
                &mut unresolved,
                id,
                &text[token_start..next],
                value.as_deref(),
                max_bytes,
            )?;
            memo.insert(key, value);
        }
    }

    Ok(Substituted {
        text: out,
        unresolved,
    })
}

/// Async single-pass variant of [`try_substitute`].
///
/// Scans `text` once, resolves each distinct placeholder asynchronously once,
/// and substitutes directly without exceeding `max_bytes`.
pub async fn try_substitute_async(
    text: &str,
    max_bytes: usize,
    mut resolve: impl AsyncFnMut(&str, Option<&str>) -> Option<String>,
) -> Result<Substituted, OutputTooLarge> {
    let bytes = text.as_bytes();
    if !bytes.contains(&MARKER) {
        if text.len() > max_bytes {
            return Err(OutputTooLarge);
        }
        return Ok(Substituted {
            text: text.to_owned(),
            unresolved: Vec::new(),
        });
    }

    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut unresolved: Vec<String> = Vec::new();
    let mut memo = TokenMemo::Empty;
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] != MARKER {
            let start = index;
            match bytes[index..].iter().position(|&b| b == MARKER) {
                Some(offset) => index += offset,
                None => index = bytes.len(),
            }
            append(&mut out, &text[start..index], max_bytes)?;
            continue;
        }
        let token_start = index;
        let Some((id, argument, next)) = scan_raw(text, token_start) else {
            append(&mut out, "%", max_bytes)?;
            index += 1;
            continue;
        };
        index = next;

        let key = (id, argument);
        if let Some(cached) = memo.get(key) {
            emit_token(
                &mut out,
                &mut unresolved,
                id,
                &text[token_start..next],
                cached,
                max_bytes,
            )?;
        } else {
            let value = resolve(id, argument).await;
            emit_token(
                &mut out,
                &mut unresolved,
                id,
                &text[token_start..next],
                value.as_deref(),
                max_bytes,
            )?;
            memo.insert(key, value);
        }
    }

    Ok(Substituted {
        text: out,
        unresolved,
    })
}

type TokenKey<'a> = (&'a str, Option<&'a str>);

enum TokenMemo<'a> {
    Empty,
    One(TokenKey<'a>, Option<String>),
    Many(HashMap<TokenKey<'a>, Option<String>>),
}

impl<'a> TokenMemo<'a> {
    fn get(&self, key: TokenKey<'a>) -> Option<Option<&str>> {
        match self {
            Self::Empty => None,
            Self::One(first_key, value) => (*first_key == key).then_some(value.as_deref()),
            Self::Many(map) => map.get(&key).map(Option::as_deref),
        }
    }

    fn insert(&mut self, key: TokenKey<'a>, value: Option<String>) {
        match self {
            Self::Empty => *self = Self::One(key, value),
            Self::One(first_key, first_value) => {
                if *first_key == key {
                    *first_value = value;
                    return;
                }
                let mut map = HashMap::with_capacity(4);
                map.insert(*first_key, first_value.take());
                map.insert(key, value);
                *self = Self::Many(map);
            }
            Self::Many(map) => {
                map.insert(key, value);
            }
        }
    }
}

fn emit_token(
    out: &mut String,
    unresolved: &mut Vec<String>,
    id: &str,
    raw: &str,
    value: Option<&str>,
    max_bytes: usize,
) -> Result<(), OutputTooLarge> {
    match value {
        Some(value) => append(out, value, max_bytes),
        None => {
            append(out, raw, max_bytes)?;
            if !unresolved.iter().any(|seen| seen == id) {
                unresolved.push(id.to_owned());
            }
            Ok(())
        }
    }
}

fn append(out: &mut String, value: &str, max_bytes: usize) -> Result<(), OutputTooLarge> {
    if value.len() > max_bytes.saturating_sub(out.len()) {
        return Err(OutputTooLarge);
    }
    out.push_str(value);
    Ok(())
}
