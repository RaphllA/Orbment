use crate::mft_engine::MftTree;
use orbment_core::config::FileSearchConfig;
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

#[derive(Clone, Debug, Serialize)]
pub struct SearchResult {
    pub path: String,
    pub name: String,
    pub logical_size: u64,
    /// Everything's IPC does not expose allocation size; zero means unavailable there.
    pub allocated_size: u64,
    pub is_directory: bool,
    pub score: u64,
}

fn push_lowercase(src: &str, out: &mut String) {
    if src.is_ascii() {
        out.reserve(src.len());
        for &byte in src.as_bytes() {
            out.push(byte.to_ascii_lowercase() as char);
        }
        return;
    }
    if src.contains('\u{03A3}') {
        out.push_str(&src.to_lowercase());
        return;
    }
    out.reserve(src.len());
    for ch in src.chars() {
        if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
}

fn normalize_path_into(path: &str, out: &mut String) {
    out.clear();
    if path.is_ascii() {
        out.reserve(path.len());
        for &byte in path.as_bytes() {
            let mapped = if byte == b'/' {
                b'\\'
            } else {
                byte.to_ascii_lowercase()
            };
            out.push(mapped as char);
        }
    } else if path.contains('\u{03A3}') {
        let lower = path.replace('/', "\\").to_lowercase();
        out.push_str(&lower);
    } else {
        out.reserve(path.len());
        for ch in path.chars() {
            if ch == '/' {
                out.push('\\');
            } else if ch.is_ascii() {
                out.push(ch.to_ascii_lowercase());
            } else {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    if out.starts_with("\\\\?\\unc\\") {
        out.drain(2..8);
    } else if out.starts_with("\\\\?\\") {
        out.drain(..4);
    }
    let trimmed = out.trim_end_matches('\\').len();
    out.truncate(trimmed);
}

pub(crate) fn normalized_path(path: &str) -> String {
    let mut out = String::new();
    normalize_path_into(path, &mut out);
    out
}

pub(crate) fn within_path(path: &str, parent: &str) -> bool {
    path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('\\'))
}

#[derive(Clone, Debug)]
enum Predicate {
    Text(String),
    Extension(Vec<String>),
    Size(Bounds),
    Modified(Bounds),
    Directory(bool),
}

#[derive(Clone, Debug)]
struct Term {
    negate: bool,
    predicate: Predicate,
}

#[derive(Clone, Copy, Debug)]
struct Bounds {
    min: i128,
    max: i128,
}

impl Bounds {
    fn contains(self, value: i128) -> bool {
        value >= self.min && value <= self.max
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Query(Vec<Term>);

impl Query {
    pub(crate) fn parse(input: &str) -> Result<Self, String> {
        let mut terms = Vec::new();
        for token in tokenize(input)? {
            let (negate, token) = token
                .strip_prefix('!')
                .map_or((false, token.as_str()), |s| (true, s));
            if token.is_empty() {
                return Err("Missing expression after !".into());
            }
            let lower = token.to_lowercase();
            let predicate = if let Some(value) = lower.strip_prefix("ext:") {
                let extensions: Vec<_> = value
                    .split(';')
                    .map(|s| s.trim_start_matches('.').to_owned())
                    .collect();
                if extensions.iter().any(String::is_empty) {
                    return Err("ext: requires a semicolon-separated extension list".into());
                }
                Predicate::Extension(extensions)
            } else if let Some(value) = lower.strip_prefix("size:") {
                Predicate::Size(parse_bounds(value, parse_size)?)
            } else if lower.starts_with(['>', '<', '=']) {
                Predicate::Size(parse_bounds(&lower, parse_size)?)
            } else if let Some(value) = lower
                .strip_prefix("dm:")
                .or_else(|| lower.strip_prefix("modified:"))
                .or_else(|| lower.strip_prefix("mtime:"))
                .or_else(|| lower.strip_prefix("date:"))
            {
                Predicate::Modified(parse_bounds(value, parse_time)?)
            } else if lower == "file:" {
                Predicate::Directory(false)
            } else if lower == "folder:" {
                Predicate::Directory(true)
            } else {
                Predicate::Text(lower.replace('/', "\\"))
            };
            terms.push(Term { negate, predicate });
        }
        Ok(Self(terms))
    }

    #[cfg(test)]
    pub(crate) fn score(
        &self,
        name: &str,
        path: &str,
        size: u64,
        modified: i64,
        directory: bool,
    ) -> Option<u64> {
        self.score_normalized(
            &name.to_lowercase(),
            &normalized_path(path),
            size,
            modified,
            directory,
        )
    }

    #[cfg(test)]
    fn score_normalized(
        &self,
        name: &str,
        path: &str,
        size: u64,
        modified: i64,
        directory: bool,
    ) -> Option<u64> {
        let mut score = 0u64;
        for term in &self.0 {
            let (matches, weight) = match &term.predicate {
                Predicate::Text(text) => {
                    let haystack = if text.contains(['\\', ':']) {
                        path
                    } else {
                        name
                    };
                    if text.contains(['*', '?']) {
                        (wildcard(text, haystack), 200)
                    } else {
                        let weight = if haystack == text {
                            1000
                        } else if haystack.starts_with(text) {
                            500
                        } else {
                            100
                        };
                        (haystack.contains(text), weight)
                    }
                }
                Predicate::Extension(extensions) => {
                    let ext = name.rsplit_once('.').map(|(_, ext)| ext);
                    (
                        !directory
                            && ext.is_some_and(|ext| {
                                extensions.iter().any(|candidate| candidate == ext)
                            }),
                        0,
                    )
                }
                Predicate::Size(bounds) => (!directory && bounds.contains(i128::from(size)), 0),
                Predicate::Modified(bounds) => (bounds.contains(i128::from(modified)), 0),
                Predicate::Directory(expected) => (directory == *expected, 0),
            };
            if matches == term.negate {
                return None;
            }
            if !term.negate {
                score = score.saturating_add(weight);
            }
        }
        Some(score)
    }
}

fn tokenize(input: &str) -> Result<Vec<String>, String> {
    if input.contains('\0') {
        return Err("Search query contains a NUL character".into());
    }
    let mut quoted = false;
    let mut token = String::new();
    let mut tokens = Vec::new();
    for ch in input.chars() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            if !token.is_empty() {
                tokens.push(std::mem::take(&mut token));
            }
        } else {
            token.push(ch);
        }
    }
    if quoted {
        return Err("Unterminated quoted search phrase".into());
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Ok(tokens)
}

fn parse_bounds(value: &str, parse: fn(&str) -> Result<Bounds, String>) -> Result<Bounds, String> {
    if let Some((low, high)) = value.split_once("..") {
        let min = if low.is_empty() {
            i128::MIN
        } else {
            parse(low)?.min
        };
        let max = if high.is_empty() {
            i128::MAX
        } else {
            parse(high)?.max
        };
        if min > max || (low.is_empty() && high.is_empty()) {
            return Err(format!("Invalid filter range: {value}"));
        }
        return Ok(Bounds { min, max });
    }
    let (operator, operand) = [">=", "<=", ">", "<", "="]
        .into_iter()
        .find_map(|op| value.strip_prefix(op).map(|v| (op, v)))
        .unwrap_or(("=", value));
    let parsed = parse(operand)?;
    Ok(match operator {
        ">" => Bounds {
            min: parsed.max + 1,
            max: i128::MAX,
        },
        ">=" => Bounds {
            min: parsed.min,
            max: i128::MAX,
        },
        "<" => Bounds {
            min: i128::MIN,
            max: parsed.min - 1,
        },
        "<=" => Bounds {
            min: i128::MIN,
            max: parsed.max,
        },
        _ => parsed,
    })
}

fn parse_size(input: &str) -> Result<Bounds, String> {
    let split = input
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(input.len());
    let (number, unit) = input.split_at(split);
    let multiplier = match unit {
        "" | "b" => 1u64,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        "p" | "pb" | "pib" => 1 << 50,
        _ => return Err(format!("Invalid size unit: {input}")),
    };
    let (integer, fraction) = number.split_once('.').unwrap_or((number, ""));
    let invalid = || format!("Invalid size: {input}");
    if integer.is_empty() || fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let integer = integer.parse::<u64>().map_err(|_| invalid())?;
    let fraction_value = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>().map_err(|_| invalid())?
    };
    let scale = 10u64.pow(fraction.len() as u32);
    let fractional_bytes =
        (u128::from(fraction_value) * u128::from(multiplier)) / u128::from(scale);
    let value = u128::from(integer) * u128::from(multiplier) + fractional_bytes;
    if value > u128::from(u64::MAX) {
        return Err(invalid());
    }
    Ok(Bounds {
        min: value as i128,
        max: value as i128,
    })
}

// Calendar dates are UTC; a bare date matches the entire day, not just midnight.
fn parse_time(input: &str) -> Result<Bounds, String> {
    let input = input.strip_suffix('z').unwrap_or(input);
    let (date, time) = input
        .split_once('t')
        .map_or((input, None), |(d, t)| (d, Some(t)));
    let invalid =
        || format!("Invalid UTC date (expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS): {input}");
    let fields: Vec<_> = date.split('-').collect();
    if fields.len() != 3 || fields[0].len() != 4 || fields[1].len() != 2 || fields[2].len() != 2 {
        return Err(invalid());
    }
    let year = fields[0].parse::<i64>().map_err(|_| invalid())?;
    let month = fields[1].parse::<i64>().map_err(|_| invalid())?;
    let day = fields[2].parse::<i64>().map_err(|_| invalid())?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1601..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days[(month - 1) as usize]
    {
        return Err(invalid());
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year / 400;
    let yoe = adjusted_year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let unix_days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    let seconds = if let Some(time) = time {
        let parts: Vec<_> = time.split(':').collect();
        if parts.len() != 3 || parts.iter().any(|p| p.len() != 2) {
            return Err(invalid());
        }
        let hour = parts[0].parse::<u32>().map_err(|_| invalid())?;
        let minute = parts[1].parse::<u32>().map_err(|_| invalid())?;
        let second = parts[2].parse::<u32>().map_err(|_| invalid())?;
        if hour > 23 || minute > 59 || second > 59 {
            return Err(invalid());
        }
        i64::from(hour * 3600 + minute * 60 + second)
    } else {
        0
    };
    let min = i128::from(unix_days * 86400 + seconds + 11_644_473_600) * 10_000_000;
    Ok(Bounds {
        min,
        max: min
            + if time.is_some() {
                10_000_000 - 1
            } else {
                864_000_000_000 - 1
            },
    })
}

#[cfg(test)]
fn wildcard(pattern: &str, value: &str) -> bool {
    let pattern: Vec<_> = pattern.chars().collect();
    let value: Vec<_> = value.chars().collect();
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(index) = star {
            retry += 1;
            v = retry;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// The restricted interface accepts name/path predicates only; disallow metadata probes.
pub fn validate_name_search(text: &str, limit: usize) -> Result<(), String> {
    NameSearch::parse(text, limit).map(|_| ())
}

pub struct NameSearch {
    query: Query,
    limit: usize,
}

impl NameSearch {
    pub fn parse(text: &str, limit: usize) -> Result<Self, String> {
        if !(1..=100).contains(&limit)
            || text.chars().count() > 256
            || text.chars().any(char::is_control)
        {
            return Err("Use a query of up to 256 characters and a limit from 1 to 100".into());
        }
        let query = Query::parse(text)?;
        if query.0.is_empty()
            || query
                .0
                .iter()
                .any(|t| matches!(t.predicate, Predicate::Size(_) | Predicate::Modified(_)))
        {
            return Err(
                "Supply a name, path or extension query without size or date filters".into(),
            );
        }
        Ok(Self { query, limit })
    }

    pub fn execute(
        self,
        tree: &MftTree,
        config: &FileSearchConfig,
    ) -> Result<Vec<SearchResult>, String> {
        Ok(query_parsed(
            tree,
            config,
            self.query,
            self.limit,
            &HashMap::new(),
            || false,
        )
        .unwrap_or_default())
    }
}

const CANCEL_CHECK_INTERVAL: usize = 2048;

pub fn query_builtin(
    tree: &MftTree,
    config: &FileSearchConfig,
    query: &str,
    limit: usize,
    history: &HashMap<String, u64>,
) -> Result<Vec<SearchResult>, String> {
    Ok(
        query_parsed(tree, config, Query::parse(query)?, limit, history, || false)
            .unwrap_or_default(),
    )
}

pub fn query_builtin_cancellable(
    tree: &MftTree,
    config: &FileSearchConfig,
    query: &str,
    limit: usize,
    history: &HashMap<String, u64>,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Option<Vec<SearchResult>>, String> {
    if cancelled() {
        return Ok(None);
    }
    Ok(query_parsed(
        tree,
        config,
        Query::parse(query)?,
        limit,
        history,
        cancelled,
    ))
}

const STATE_UNKNOWN: u8 = 0;
const STATE_PRUNED: u8 = 1;
const STATE_HISTORY_ONLY: u8 = 2;
const STATE_ACTIVE: u8 = 3;
const STATE_BROKEN: u8 = 4;
const STATE_IN_PROGRESS: u8 = 5;

#[derive(Clone, Copy)]
enum MetaTerm {
    Directory { negate: bool, expected: bool },
    Size { negate: bool, bounds: Bounds },
    Modified { negate: bool, bounds: Bounds },
}

impl MetaTerm {
    #[inline]
    fn matches(self, size: u64, modified: i64, directory: bool) -> bool {
        let (matched, negate) = match self {
            Self::Directory { negate, expected } => (directory == expected, negate),
            Self::Size { negate, bounds } => {
                (!directory && bounds.contains(i128::from(size)), negate)
            }
            Self::Modified { negate, bounds } => (bounds.contains(i128::from(modified)), negate),
        };
        matched != negate
    }
}

struct CompiledExt {
    negate: bool,
    extensions: Vec<String>,
    all_ascii_simple: bool,
    max_len: usize,
}

impl CompiledExt {
    fn new(negate: bool, extensions: Vec<String>) -> Self {
        let all_ascii_simple = extensions
            .iter()
            .all(|ext| ext.is_ascii() && !ext.as_bytes().contains(&b'.'));
        let max_len = extensions.iter().map(String::len).max().unwrap_or(0);
        Self {
            negate,
            extensions,
            all_ascii_simple,
            max_len,
        }
    }

    #[inline]
    fn matches(
        &self,
        name_bytes: &[u8],
        is_directory: bool,
        lower_buf: &mut String,
        lower_ready: &mut bool,
    ) -> bool {
        let matched = if is_directory {
            false
        } else if self.all_ascii_simple {
            let tail_start = name_bytes.len().saturating_sub(self.max_len + 1);
            let tail = &name_bytes[tail_start..];
            if tail.is_ascii() {
                if let Some(dot) = tail.iter().rposition(|&byte| byte == b'.') {
                    let ext = &tail[dot + 1..];
                    self.extensions
                        .iter()
                        .any(|candidate| ext.eq_ignore_ascii_case(candidate.as_bytes()))
                        && (name_bytes.is_ascii() || std::str::from_utf8(name_bytes).is_ok())
                } else {
                    false
                }
            } else {
                ensure_lower_name(name_bytes, lower_buf, lower_ready);
                lower_buf.rsplit_once('.').is_some_and(|(_, ext)| {
                    self.extensions.iter().any(|candidate| candidate == ext)
                })
            }
        } else {
            ensure_lower_name(name_bytes, lower_buf, lower_ready);
            lower_buf
                .rsplit_once('.')
                .is_some_and(|(_, ext)| self.extensions.iter().any(|candidate| candidate == ext))
        };
        matched != self.negate
    }
}

#[inline]
fn has_zero_byte(word: u64) -> u64 {
    word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080
}

#[inline]
fn find_byte_swar(hay: &[u8], needle: u8) -> Option<usize> {
    let splat = u64::from_le_bytes([needle; 8]);
    let (chunks, rem) = hay.as_chunks::<8>();
    let mut offset = 0usize;
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        let mask = has_zero_byte(word ^ splat);
        if mask != 0 {
            return Some(offset + (mask.trailing_zeros() >> 3) as usize);
        }
        offset += 8;
    }
    rem.iter()
        .position(|&b| b == needle)
        .map(|pos| offset + pos)
}

#[inline]
fn find_ascii_alpha_swar(hay: &[u8], lower: u8) -> Option<usize> {
    let splat = u64::from_le_bytes([lower; 8]);
    let (chunks, rem) = hay.as_chunks::<8>();
    let mut offset = 0usize;
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk) | 0x2020_2020_2020_2020;
        let mask = has_zero_byte(word ^ splat);
        if mask != 0 {
            return Some(offset + (mask.trailing_zeros() >> 3) as usize);
        }
        offset += 8;
    }
    rem.iter()
        .position(|&b| (b | 0x20) == lower)
        .map(|pos| offset + pos)
}

#[inline]
fn find_bytes_swar(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let needle_len = needle.len();
    if needle_len == 0 {
        return Some(0);
    }
    if hay.len() < needle_len {
        return None;
    }
    let first_byte = needle[0];
    if needle_len == 1 {
        return find_byte_swar(hay, first_byte);
    }
    let last_idx = needle_len - 1;
    let last_byte = needle[last_idx];
    let limit = hay.len() - needle_len;
    let mut start = 0usize;
    while start <= limit {
        let search_slice = &hay[start + last_idx..=limit + last_idx];
        let rel = find_byte_swar(search_slice, last_byte)?;
        let candidate = start + rel;
        if hay[candidate] == first_byte
            && hay[candidate + 1..candidate + last_idx] == needle[1..last_idx]
        {
            return Some(candidate);
        }
        start = candidate + 1;
    }
    None
}

#[inline]
fn ascii_byte_rarity(byte: u8) -> u8 {
    match byte {
        b'e' | b'a' | b'i' | b'o' | b'n' | b'r' | b's' | b't' | b'.' => 1,
        b'l' | b'c' | b'd' | b'u' | b'p' | b'm' | b'_' | b'-' => 2,
        b'h' | b'g' | b'b' | b'f' | b'y' | b'w' | b'k' | b'v' | b'0'..=b'9' => 3,
        b'x' | b'z' | b'j' | b'q' => 5,
        _ => 4,
    }
}

/// CJK/Kana/Hangul characters have no case mappings in either direction, so a lowered
/// UTF-8 string can contain them only if the original UTF-8 bytes contain the exact bytes.
#[inline]
fn is_caseless_non_ascii(ch: char) -> bool {
    matches!(
        ch,
        '\u{3041}'..='\u{3096}'
            | '\u{30A1}'..='\u{30FA}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

fn extract_caseless_anchor(text: &str) -> Vec<u8> {
    let mut best = "";
    let mut run_start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if is_caseless_non_ascii(ch) {
            run_start.get_or_insert(idx);
        } else if let Some(start) = run_start.take() {
            let slice = &text[start..idx];
            if slice.len() > best.len() {
                best = slice;
            }
        }
    }
    if let Some(start) = run_start {
        let slice = &text[start..];
        if slice.len() > best.len() {
            best = slice;
        }
    }
    best.as_bytes().to_vec()
}

struct CompiledText {
    negate: bool,
    text: String,
    is_ascii: bool,
    has_wildcard: bool,
    pattern_chars: Vec<char>,
    first_lo: u8,
    first_is_alpha: bool,
    last_lo: u8,
    last_is_alpha: bool,
    anchor_pos: usize,
    anchor_byte: u8,
    anchor_is_alpha: bool,
    wildcard_anchor: Option<(u8, bool)>,
    ascii_non_ascii_safe: bool,
    safe_ascii_filter_byte: Option<(u8, bool)>,
    caseless_anchor: Vec<u8>,
    pure_caseless_literal: bool,
}

impl CompiledText {
    fn new(negate: bool, text: String) -> Self {
        let is_ascii = text.is_ascii();
        let has_wildcard = text.contains(['*', '?']);
        let pattern_chars = if has_wildcard {
            text.chars().collect()
        } else {
            Vec::new()
        };
        let bytes = text.as_bytes();
        let first_lo = bytes.first().copied().unwrap_or(0);
        let last_lo = bytes.last().copied().unwrap_or(0);
        let (anchor_pos, anchor_byte) = if is_ascii && !has_wildcard && !bytes.is_empty() {
            bytes
                .iter()
                .copied()
                .enumerate()
                .max_by_key(|&(_, b)| (ascii_byte_rarity(b), !b.is_ascii_lowercase()))
                .unwrap_or((0, first_lo))
        } else {
            (0, first_lo)
        };
        let wildcard_anchor = if is_ascii && has_wildcard {
            bytes
                .iter()
                .copied()
                .filter(|&b| b != b'*' && b != b'?')
                .max_by_key(|&b| (ascii_byte_rarity(b), !b.is_ascii_lowercase()))
                .map(|b| (b, b.is_ascii_lowercase()))
        } else {
            None
        };
        // Only U+0130 ('İ' -> "i\u{0307}") and U+212A ('K' -> 'k') lowercase
        // from non-ASCII into ASCII.
        let ascii_non_ascii_safe = is_ascii
            && !has_wildcard
            && !bytes.is_empty()
            && !bytes.iter().any(|&b| b == b'i' || b == b'k');
        let safe_ascii_filter_byte = if is_ascii && !ascii_non_ascii_safe {
            bytes
                .iter()
                .copied()
                .filter(|&b| b != b'*' && b != b'?' && b != b'i' && b != b'k')
                .max_by_key(|&b| (ascii_byte_rarity(b), !b.is_ascii_lowercase()))
                .map(|b| (b, b.is_ascii_lowercase()))
        } else {
            None
        };
        let caseless_anchor = if is_ascii {
            Vec::new()
        } else {
            extract_caseless_anchor(&text)
        };
        let pure_caseless_literal = !is_ascii
            && !has_wildcard
            && !caseless_anchor.is_empty()
            && caseless_anchor.len() == bytes.len();
        Self {
            negate,
            text,
            is_ascii,
            has_wildcard,
            pattern_chars,
            first_lo,
            first_is_alpha: first_lo.is_ascii_lowercase(),
            last_lo,
            last_is_alpha: last_lo.is_ascii_lowercase(),
            anchor_pos,
            anchor_byte,
            anchor_is_alpha: anchor_byte.is_ascii_lowercase(),
            wildcard_anchor,
            ascii_non_ascii_safe,
            safe_ascii_filter_byte,
            caseless_anchor,
            pure_caseless_literal,
        }
    }

    fn max_score(&self) -> u64 {
        if self.negate {
            0
        } else if self.has_wildcard {
            200
        } else {
            1000
        }
    }

    #[inline]
    fn match_ascii_bytes(&self, hay: &[u8]) -> Option<u64> {
        if !self.is_ascii {
            return None;
        }
        let needle = self.text.as_bytes();
        if self.has_wildcard {
            if let Some((byte, is_alpha)) = self.wildcard_anchor {
                let found = if is_alpha {
                    find_ascii_alpha_swar(hay, byte).is_some()
                } else {
                    find_byte_swar(hay, byte).is_some()
                };
                if !found {
                    return None;
                }
            }
            return wildcard_ascii_ci(needle, hay).then_some(200);
        }
        let needle_len = needle.len();
        if needle_len == 0 {
            return Some(if hay.is_empty() { 1000 } else { 500 });
        }
        if hay.len() < needle_len {
            return None;
        }
        if needle_len == 1 {
            let pos = if self.anchor_is_alpha {
                find_ascii_alpha_swar(hay, self.anchor_byte)?
            } else {
                find_byte_swar(hay, self.anchor_byte)?
            };
            return Some(if pos == 0 {
                if hay.len() == 1 { 1000 } else { 500 }
            } else {
                100
            });
        }
        let limit = hay.len() - needle_len;
        let anchor_pos = self.anchor_pos;
        let last_offset = needle_len - 1;
        let mut start = 0usize;
        while start <= limit {
            let search_slice = &hay[start + anchor_pos..=limit + anchor_pos];
            let rel = if self.anchor_is_alpha {
                find_ascii_alpha_swar(search_slice, self.anchor_byte)?
            } else {
                find_byte_swar(search_slice, self.anchor_byte)?
            };
            let candidate = start + rel;
            let first = hay[candidate];
            let first_ok = if self.first_is_alpha {
                (first | 0x20) == self.first_lo
            } else {
                first == self.first_lo
            };
            if first_ok {
                let last = hay[candidate + last_offset];
                let last_ok = if self.last_is_alpha {
                    (last | 0x20) == self.last_lo
                } else {
                    last == self.last_lo
                };
                if last_ok
                    && hay[candidate + 1..candidate + last_offset]
                        .eq_ignore_ascii_case(&needle[1..last_offset])
                {
                    return Some(if candidate == 0 {
                        if hay.len() == needle_len { 1000 } else { 500 }
                    } else {
                        100
                    });
                }
            }
            start = candidate + 1;
        }
        None
    }

    #[inline]
    fn match_lower_str(&self, haystack: &str, chars_buf: &mut Vec<char>) -> Option<u64> {
        if self.has_wildcard {
            let matched = if self.is_ascii && haystack.is_ascii() {
                wildcard_ascii_ci(self.text.as_bytes(), haystack.as_bytes())
            } else {
                chars_buf.clear();
                chars_buf.extend(haystack.chars());
                wildcard_chars(&self.pattern_chars, chars_buf)
            };
            matched.then_some(200)
        } else if haystack == self.text {
            Some(1000)
        } else if haystack.starts_with(&self.text) {
            Some(500)
        } else if haystack.contains(&self.text) {
            Some(100)
        } else {
            None
        }
    }

    #[inline]
    fn eval_name(
        &self,
        name_bytes: &[u8],
        lower_buf: &mut String,
        lower_ready: &mut bool,
        chars_buf: &mut Vec<char>,
    ) -> Option<u64> {
        let hit = if self.ascii_non_ascii_safe {
            self.match_ascii_bytes(name_bytes)
                .filter(|_| name_bytes.is_ascii() || std::str::from_utf8(name_bytes).is_ok())
        } else if self.is_ascii {
            if name_bytes.is_ascii() {
                self.match_ascii_bytes(name_bytes)
            } else if let Some((byte, is_alpha)) = self.safe_ascii_filter_byte {
                let found = if is_alpha {
                    find_ascii_alpha_swar(name_bytes, byte).is_some()
                } else {
                    find_byte_swar(name_bytes, byte).is_some()
                };
                if found {
                    ensure_lower_name(name_bytes, lower_buf, lower_ready);
                    self.match_lower_str(lower_buf, chars_buf)
                } else {
                    None
                }
            } else {
                ensure_lower_name(name_bytes, lower_buf, lower_ready);
                self.match_lower_str(lower_buf, chars_buf)
            }
        } else if self.pure_caseless_literal {
            find_bytes_swar(name_bytes, self.text.as_bytes()).and_then(|pos| {
                if std::str::from_utf8(name_bytes).is_err() {
                    return None;
                }
                Some(if pos == 0 {
                    if name_bytes.len() == self.text.len() {
                        1000
                    } else {
                        500
                    }
                } else {
                    100
                })
            })
        } else if !self.caseless_anchor.is_empty() {
            if find_bytes_swar(name_bytes, &self.caseless_anchor).is_some() {
                ensure_lower_name(name_bytes, lower_buf, lower_ready);
                self.match_lower_str(lower_buf, chars_buf)
            } else {
                None
            }
        } else if name_bytes.is_ascii() {
            None
        } else {
            ensure_lower_name(name_bytes, lower_buf, lower_ready);
            self.match_lower_str(lower_buf, chars_buf)
        };
        if hit.is_some() == self.negate {
            None
        } else if self.negate {
            Some(0)
        } else {
            hit
        }
    }

    #[inline]
    fn eval_normalized_path(
        &self,
        normalized_path: &str,
        chars_buf: &mut Vec<char>,
    ) -> Option<u64> {
        let hit = self.match_lower_str(normalized_path, chars_buf);
        if hit.is_some() == self.negate {
            None
        } else if self.negate {
            Some(0)
        } else {
            hit
        }
    }
}

fn wildcard_ascii_ci(pattern: &[u8], value: &[u8]) -> bool {
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || value[v].to_ascii_lowercase() == pattern[p])
        {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(index) = star {
            retry += 1;
            v = retry;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn wildcard_chars(pattern: &[char], value: &[char]) -> bool {
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(index) = star {
            retry += 1;
            v = retry;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[inline]
fn ensure_lower_name(name_bytes: &[u8], lower_buf: &mut String, lower_ready: &mut bool) {
    if *lower_ready {
        return;
    }
    lower_buf.clear();
    if let Ok(name) = std::str::from_utf8(name_bytes) {
        push_lowercase(name, lower_buf);
    }
    *lower_ready = true;
}

#[inline]
fn raw_name_bytes(tree: &MftTree, index: usize) -> &[u8] {
    let Some(node) = tree.nodes.get(index) else {
        return b"";
    };
    let start = node.name_offset as usize;
    start
        .checked_add(usize::from(node.name_len))
        .and_then(|end| tree.strings.get(start..end))
        .unwrap_or(b"")
}

#[inline]
fn may_escape_parent_prefix(bytes: &[u8]) -> bool {
    bytes.is_empty() || bytes[0] == b'\\' || bytes[0] == b'/' || bytes.get(1) == Some(&b':')
}

#[inline]
fn is_fast_component(bytes: &[u8]) -> bool {
    if may_escape_parent_prefix(bytes) {
        return false;
    }
    let last = bytes[bytes.len() - 1];
    if last == b'\\' || last == b'/' {
        return false;
    }
    bytes.is_ascii() || std::str::from_utf8(bytes).is_ok()
}

fn dir_child_prefix(raw_path: &str) -> String {
    if raw_path.is_empty() || raw_path.ends_with(['\\', '/', ':']) {
        raw_path.to_owned()
    } else {
        format!("{raw_path}\\")
    }
}

/// Use the same compiled predicates for the disk view and the search window.
/// Keep normalization buffers between files and only construct a path when needed.
pub(crate) struct DiskQuery {
    query: CompiledQuery,
    lower: String,
    chars: Vec<char>,
}

impl DiskQuery {
    pub(crate) fn parse(filter: &str) -> Result<Self, String> {
        Ok(Self {
            query: CompiledQuery::compile(Query::parse(filter)?, 0, 0),
            lower: String::new(),
            chars: Vec::new(),
        })
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.query.meta_terms.is_empty()
            && self.query.name_terms.is_empty()
            && self.query.ext_terms.is_empty()
            && !self.needs_path()
    }
    pub(crate) fn needs_path(&self) -> bool {
        !self.query.path_terms.is_empty()
    }
    pub(crate) fn matches_disk_without_path(
        &mut self,
        name: &str,
        size: u64,
        modified: i64,
        directory: bool,
    ) -> bool {
        let mut ready = false;
        self.query.matches_meta(size, modified, directory)
            && self
                .query
                .score_name_and_ext(
                    name.as_bytes(),
                    directory,
                    &mut self.lower,
                    &mut ready,
                    &mut self.chars,
                )
                .is_some()
    }
    pub(crate) fn matches_disk_path_terms(&mut self, path: &str) -> bool {
        normalize_path_into(path, &mut self.lower);
        self.query
            .score_path(&self.lower, &mut self.chars)
            .is_some()
    }
}

struct CompiledQuery {
    meta_terms: Vec<MetaTerm>,
    ext_terms: Vec<CompiledExt>,
    name_terms: Vec<CompiledText>,
    path_terms: Vec<CompiledText>,
    max_path_score: u64,
    zero_query_score: bool,
    eager_dir_prune: bool,
}

impl CompiledQuery {
    fn compile(query: Query, node_count: usize, limit: usize) -> Self {
        let mut meta_terms = Vec::new();
        let mut ext_terms = Vec::new();
        let mut name_terms = Vec::new();
        let mut path_terms = Vec::new();
        for term in query.0 {
            match term.predicate {
                Predicate::Directory(expected) => meta_terms.push(MetaTerm::Directory {
                    negate: term.negate,
                    expected,
                }),
                Predicate::Size(bounds) => meta_terms.push(MetaTerm::Size {
                    negate: term.negate,
                    bounds,
                }),
                Predicate::Modified(bounds) => meta_terms.push(MetaTerm::Modified {
                    negate: term.negate,
                    bounds,
                }),
                Predicate::Extension(exts) => ext_terms.push(CompiledExt::new(term.negate, exts)),
                Predicate::Text(text) if text.contains(['\\', ':']) => {
                    path_terms.push(CompiledText::new(term.negate, text));
                }
                Predicate::Text(text) => {
                    name_terms.push(CompiledText::new(term.negate, text));
                }
            }
        }
        // Check non-negated and most selective predicates first.
        ext_terms.sort_by_key(|term| (term.negate, term.extensions.len()));
        name_terms.sort_by(|left, right| {
            (left.negate, left.has_wildcard)
                .cmp(&(right.negate, right.has_wildcard))
                .then_with(|| right.text.len().cmp(&left.text.len()))
        });
        let max_path_score = path_terms
            .iter()
            .fold(0u64, |acc, term| acc.saturating_add(term.max_score()));
        let zero_query_score = max_path_score == 0 && name_terms.iter().all(|term| term.negate);
        let has_selective_filter = ext_terms.iter().any(|term| !term.negate)
            || name_terms.iter().any(|term| !term.negate)
            || path_terms.iter().any(|term| !term.negate)
            || meta_terms
                .iter()
                .any(|term| matches!(term, MetaTerm::Size { .. } | MetaTerm::Modified { .. }));
        let eager_dir_prune = zero_query_score && !has_selective_filter && node_count > limit;
        Self {
            meta_terms,
            ext_terms,
            name_terms,
            path_terms,
            max_path_score,
            zero_query_score,
            eager_dir_prune,
        }
    }

    #[inline]
    fn matches_meta(&self, size: u64, modified: i64, is_directory: bool) -> bool {
        self.meta_terms
            .iter()
            .all(|term| term.matches(size, modified, is_directory))
    }

    #[inline]
    fn score_name_and_ext(
        &self,
        name_bytes: &[u8],
        is_directory: bool,
        lower_buf: &mut String,
        lower_ready: &mut bool,
        chars_buf: &mut Vec<char>,
    ) -> Option<u64> {
        for ext in &self.ext_terms {
            if !ext.matches(name_bytes, is_directory, lower_buf, lower_ready) {
                return None;
            }
        }
        let mut score = 0u64;
        for term in &self.name_terms {
            let weight = term.eval_name(name_bytes, lower_buf, lower_ready, chars_buf)?;
            score = score.saturating_add(weight);
        }
        Some(score)
    }

    #[inline]
    fn score_path(&self, normalized_path: &str, chars_buf: &mut Vec<char>) -> Option<u64> {
        let mut score = 0u64;
        for term in &self.path_terms {
            let weight = term.eval_normalized_path(normalized_path, chars_buf)?;
            score = score.saturating_add(weight);
        }
        Some(score)
    }
}

struct TopEntry(SearchResult);

impl TopEntry {
    fn cmp_worst_first(&self, other: &Self) -> Ordering {
        other
            .0
            .score
            .cmp(&self.0.score)
            .then_with(|| self.0.path.cmp(&other.0.path))
    }
}

impl PartialEq for TopEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_worst_first(other) == Ordering::Equal
    }
}

impl Eq for TopEntry {}

impl PartialOrd for TopEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_worst_first(other)
    }
}

struct TopK {
    limit: usize,
    heap: BinaryHeap<TopEntry>,
    seed_cutoff: Option<(u64, String)>,
    cutoff_gen: u64,
}

impl TopK {
    fn new(limit: usize, seed_cutoff: Option<(u64, String)>) -> Self {
        Self {
            limit,
            heap: BinaryHeap::with_capacity(limit.min(1024)),
            cutoff_gen: u64::from(seed_cutoff.is_some()),
            seed_cutoff,
        }
    }

    #[inline]
    fn cutoff(&self) -> Option<(u64, &str, bool)> {
        let heap_cutoff = if self.heap.len() == self.limit {
            self.heap
                .peek()
                .map(|entry| (entry.0.score, entry.0.path.as_str(), true))
        } else {
            None
        };
        match (heap_cutoff, self.seed_cutoff.as_ref()) {
            (Some(heap), Some((seed_score, seed_path))) => {
                if heap.0 > *seed_score || (heap.0 == *seed_score && heap.1 <= seed_path.as_str()) {
                    Some(heap)
                } else {
                    Some((*seed_score, seed_path.as_str(), false))
                }
            }
            (Some(heap), None) => Some(heap),
            (None, Some((seed_score, seed_path))) => Some((*seed_score, seed_path.as_str(), false)),
            (None, None) => None,
        }
    }

    #[inline]
    fn would_accept(&self, score: u64, path: &str) -> bool {
        if self.heap.len() < self.limit {
            return true;
        }
        let Some(worst) = self.heap.peek() else {
            return true;
        };
        score > worst.0.score || (score == worst.0.score && path < worst.0.path.as_str())
    }

    fn push(&mut self, result: SearchResult) {
        if self.heap.len() < self.limit {
            self.heap.push(TopEntry(result));
            if self.heap.len() == self.limit {
                self.cutoff_gen = self.cutoff_gen.wrapping_add(1);
            }
            return;
        }
        if let Some(worst) = self.heap.peek()
            && (result.score > worst.0.score
                || (result.score == worst.0.score && result.path < worst.0.path))
        {
            self.heap.pop();
            self.heap.push(TopEntry(result));
            self.cutoff_gen = self.cutoff_gen.wrapping_add(1);
        }
    }

    fn into_sorted(self) -> Vec<SearchResult> {
        let mut results: Vec<_> = self.heap.into_iter().map(|entry| entry.0).collect();
        results.sort_unstable_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        results
    }
}

struct ScopeAndHistory {
    included: Vec<String>,
    excluded: Vec<String>,
    history: HashMap<String, u64>,
    sorted_positive_history: Vec<String>,
    history_basenames: HashSet<String>,
    has_empty_history: bool,
}

impl ScopeAndHistory {
    fn new(config: &FileSearchConfig, raw_history: &HashMap<String, u64>) -> Self {
        let included: Vec<_> = config
            .included_drives
            .iter()
            .map(|path| {
                let normalized = normalized_path(path);
                if normalized.len() == 1 {
                    format!("{normalized}:")
                } else {
                    normalized
                }
            })
            .collect();
        let excluded: Vec<_> = config
            .exclude_paths
            .iter()
            .map(|path| normalized_path(path))
            .collect();
        let mut history = HashMap::<String, u64>::new();
        for (path, count) in raw_history {
            history
                .entry(normalized_path(path))
                .and_modify(|old| *old = (*old).max(*count))
                .or_insert(*count);
        }
        let mut sorted_positive_history = Vec::new();
        let mut history_basenames = HashSet::new();
        let mut has_empty_history = false;
        for (path, &count) in &history {
            if count > 0 {
                if path.is_empty() {
                    has_empty_history = true;
                }
                sorted_positive_history.push(path.clone());
                let basename = path.rsplit('\\').next().unwrap_or(path.as_str());
                history_basenames.insert(basename.to_owned());
            }
        }
        sorted_positive_history.sort_unstable();
        Self {
            included,
            excluded,
            history,
            sorted_positive_history,
            history_basenames,
            has_empty_history,
        }
    }

    #[inline]
    fn allows_path(&self, normalized: &str) -> bool {
        (self.included.is_empty()
            || self
                .included
                .iter()
                .any(|root| within_path(normalized, root)))
            && !self
                .excluded
                .iter()
                .any(|root| within_path(normalized, root))
    }

    #[inline]
    fn history_bonus(&self, normalized: &str) -> u64 {
        if self.sorted_positive_history.is_empty() {
            return 0;
        }
        self.history
            .get(normalized)
            .copied()
            .unwrap_or(0)
            .saturating_mul(10_000)
    }

    #[inline]
    fn subtree_excluded(&self, dir_norm: &str) -> bool {
        self.excluded.iter().any(|root| within_path(dir_norm, root))
            || (!self.included.is_empty()
                && !self
                    .included
                    .iter()
                    .any(|root| within_path(dir_norm, root) || within_path(root, dir_norm)))
    }

    fn has_history_under(&self, dir_norm: &str) -> bool {
        if self.sorted_positive_history.is_empty() || dir_norm.is_empty() {
            return false;
        }
        let pos = self
            .sorted_positive_history
            .partition_point(|key| cmp_key_to_dir_prefix(key, dir_norm) == Ordering::Less);
        self.sorted_positive_history.get(pos).is_some_and(|key| {
            key.as_bytes().starts_with(dir_norm.as_bytes())
                && key.as_bytes().get(dir_norm.len()) == Some(&b'\\')
        })
    }

    #[inline]
    fn maybe_history_name(
        &self,
        name_bytes: &[u8],
        lower_buf: &mut String,
        lower_ready: &mut bool,
    ) -> bool {
        if self.history_basenames.is_empty() {
            return false;
        }
        if self.has_empty_history || name_bytes.contains(&b'/') || name_bytes.contains(&b'\\') {
            return true;
        }
        if name_bytes.is_ascii() && name_bytes.len() <= 256 {
            let mut stack = [0u8; 256];
            for (dst, &src) in stack.iter_mut().zip(name_bytes.iter()) {
                *dst = src.to_ascii_lowercase();
            }
            // All bytes are ASCII, so the lowercase buffer is guaranteed valid UTF-8.
            if let Ok(lower) = std::str::from_utf8(&stack[..name_bytes.len()]) {
                return self.history_basenames.contains(lower);
            }
        }
        ensure_lower_name(name_bytes, lower_buf, lower_ready);
        self.history_basenames.contains(lower_buf.as_str())
    }
}

fn cmp_key_to_dir_prefix(key: &str, dir_norm: &str) -> Ordering {
    let key_bytes = key.as_bytes();
    let dir_bytes = dir_norm.as_bytes();
    let common = key_bytes.len().min(dir_bytes.len());
    match key_bytes[..common].cmp(&dir_bytes[..common]) {
        Ordering::Equal => match key_bytes.len().cmp(&dir_bytes.len()) {
            Ordering::Less | Ordering::Equal => Ordering::Less,
            Ordering::Greater => key_bytes[dir_bytes.len()].cmp(&b'\\'),
        },
        other => other,
    }
}

struct ActiveDir {
    child_prefix: String,
    can_prune: bool,
    has_history: bool,
    checked_gen: u64,
}

struct HistoryDir {
    child_prefix: String,
}

struct DirPruner {
    states: Vec<u8>,
    active_dirs: HashMap<u32, ActiveDir>,
    history_dirs: HashMap<u32, HistoryDir>,
    chain: Vec<u32>,
    allow_cutoff_prune: bool,
}

impl DirPruner {
    fn new(node_count: usize, allow_cutoff_prune: bool) -> Self {
        Self {
            states: vec![STATE_UNKNOWN; node_count],
            active_dirs: HashMap::new(),
            history_dirs: HashMap::new(),
            chain: Vec::with_capacity(32),
            allow_cutoff_prune,
        }
    }

    fn refresh_active_dir(&mut self, dir: u32, top_k: &TopK) -> u8 {
        let Some(entry) = self.active_dirs.get_mut(&dir) else {
            return self.states[dir as usize];
        };
        if entry.checked_gen == top_k.cutoff_gen {
            return STATE_ACTIVE;
        }
        let pruned = self.allow_cutoff_prune
            && entry.can_prune
            && top_k
                .cutoff()
                .is_some_and(|(score, path, _)| score > 0 || entry.child_prefix.as_str() >= path);
        if !pruned {
            entry.checked_gen = top_k.cutoff_gen;
            return STATE_ACTIVE;
        }
        if let Some(removed) = self.active_dirs.remove(&dir) {
            if removed.has_history {
                self.history_dirs.insert(
                    dir,
                    HistoryDir {
                        child_prefix: removed.child_prefix,
                    },
                );
                self.states[dir as usize] = STATE_HISTORY_ONLY;
                STATE_HISTORY_ONLY
            } else {
                self.states[dir as usize] = STATE_PRUNED;
                STATE_PRUNED
            }
        } else {
            self.states[dir as usize]
        }
    }

    fn resolve_dir(
        &mut self,
        tree: &MftTree,
        scope: &ScopeAndHistory,
        top_k: &TopK,
        start: u32,
        norm_buf: &mut String,
    ) -> u8 {
        let node_count = tree.nodes.len();
        self.chain.clear();
        let mut current = start;
        let anchor = loop {
            let current_idx = current as usize;
            if current_idx >= node_count {
                for &node_id in &self.chain {
                    self.states[node_id as usize] = STATE_BROKEN;
                }
                return STATE_BROKEN;
            }
            let state = self.states[current_idx];
            if state == STATE_IN_PROGRESS {
                for &node_id in &self.chain {
                    self.states[node_id as usize] = STATE_BROKEN;
                }
                return STATE_BROKEN;
            }
            if state != STATE_UNKNOWN {
                break Some(current);
            }
            self.states[current_idx] = STATE_IN_PROGRESS;
            self.chain.push(current);
            let parent = tree.nodes[current_idx].parent_index;
            if parent == u32::MAX {
                break None;
            }
            current = parent;
        };

        enum ChainMode {
            Root,
            Active(u32),
            HistoryOnly(u32),
            Pruned,
            Broken,
        }

        let mut mode = match anchor {
            None => ChainMode::Root,
            Some(anchor_id) => {
                let state = if self.states[anchor_id as usize] == STATE_ACTIVE {
                    self.refresh_active_dir(anchor_id, top_k)
                } else {
                    self.states[anchor_id as usize]
                };
                match state {
                    STATE_ACTIVE => ChainMode::Active(anchor_id),
                    STATE_HISTORY_ONLY => ChainMode::HistoryOnly(anchor_id),
                    STATE_PRUNED => ChainMode::Pruned,
                    _ => ChainMode::Broken,
                }
            }
        };

        let cutoff = top_k.cutoff();
        let cutoff_gen = top_k.cutoff_gen;
        while let Some(dir) = self.chain.pop() {
            let dir_idx = dir as usize;
            let name_bytes = raw_name_bytes(tree, dir_idx);
            match mode {
                ChainMode::Broken => {
                    self.states[dir_idx] = STATE_BROKEN;
                }
                ChainMode::Pruned if !may_escape_parent_prefix(name_bytes) => {
                    self.states[dir_idx] = STATE_PRUNED;
                }
                ChainMode::HistoryOnly(parent_id) if is_fast_component(name_bytes) => {
                    let parent_prefix = &self.history_dirs[&parent_id].child_prefix;
                    let name = std::str::from_utf8(name_bytes).unwrap_or("");
                    let mut raw_path = String::with_capacity(parent_prefix.len() + name.len());
                    raw_path.push_str(parent_prefix);
                    raw_path.push_str(name);
                    let child_prefix = dir_child_prefix(&raw_path);
                    normalize_path_into(&raw_path, norm_buf);
                    let can_prune = child_prefix.ends_with(['\\', '/']) && !norm_buf.is_empty();
                    if can_prune
                        && (scope.subtree_excluded(norm_buf) || !scope.has_history_under(norm_buf))
                    {
                        self.states[dir_idx] = STATE_PRUNED;
                        mode = ChainMode::Pruned;
                    } else {
                        self.history_dirs.insert(dir, HistoryDir { child_prefix });
                        self.states[dir_idx] = STATE_HISTORY_ONLY;
                        mode = ChainMode::HistoryOnly(dir);
                    }
                }
                _ => {
                    let raw_path = match mode {
                        ChainMode::Active(parent_id) if is_fast_component(name_bytes) => {
                            let parent_prefix = &self.active_dirs[&parent_id].child_prefix;
                            let name = std::str::from_utf8(name_bytes).unwrap_or("");
                            let mut combined =
                                String::with_capacity(parent_prefix.len() + name.len());
                            combined.push_str(parent_prefix);
                            combined.push_str(name);
                            combined
                        }
                        _ => tree.path(dir_idx).to_string_lossy().into_owned(),
                    };
                    let child_prefix = dir_child_prefix(&raw_path);
                    normalize_path_into(&raw_path, norm_buf);
                    let can_prune = child_prefix.ends_with(['\\', '/']) && !norm_buf.is_empty();
                    if can_prune && scope.subtree_excluded(norm_buf) {
                        self.states[dir_idx] = STATE_PRUNED;
                        mode = ChainMode::Pruned;
                        continue;
                    }
                    let has_history = !can_prune || scope.has_history_under(norm_buf);
                    let cutoff_pruned = self.allow_cutoff_prune
                        && can_prune
                        && cutoff.is_some_and(|(score, path, _)| {
                            score > 0 || child_prefix.as_str() >= path
                        });
                    if cutoff_pruned {
                        if has_history {
                            self.history_dirs.insert(dir, HistoryDir { child_prefix });
                            self.states[dir_idx] = STATE_HISTORY_ONLY;
                            mode = ChainMode::HistoryOnly(dir);
                        } else {
                            self.states[dir_idx] = STATE_PRUNED;
                            mode = ChainMode::Pruned;
                        }
                        continue;
                    }
                    self.active_dirs.insert(
                        dir,
                        ActiveDir {
                            child_prefix,
                            can_prune,
                            has_history,
                            checked_gen: cutoff_gen,
                        },
                    );
                    self.states[dir_idx] = STATE_ACTIVE;
                    mode = ChainMode::Active(dir);
                }
            }
        }
        self.states[start as usize]
    }
}

fn volume_scan_ranges(tree: &MftTree) -> Vec<(usize, usize)> {
    let node_count = tree.nodes.len();
    if node_count == 0 {
        return Vec::new();
    }
    if tree.volumes.is_empty() {
        return vec![(0, node_count)];
    }
    let mut intervals: Vec<(usize, usize)> = Vec::with_capacity(tree.volumes.len());
    for volume in &tree.volumes {
        let start = volume.first_node_index as usize;
        let Some(end) = start.checked_add(volume.node_count as usize) else {
            return vec![(0, node_count)];
        };
        if start >= end || end > node_count {
            return vec![(0, node_count)];
        }
        intervals.push((start, end));
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    for pair in intervals.windows(2) {
        if pair[0].1 > pair[1].0 {
            return vec![(0, node_count)];
        }
    }
    let mut ranges = Vec::with_capacity(intervals.len() + 2);
    let mut cursor = 0usize;
    for (start, end) in intervals {
        if cursor < start {
            ranges.push((cursor, start));
        }
        ranges.push((start, end));
        cursor = end;
    }
    if cursor < node_count {
        ranges.push((cursor, node_count));
    }
    ranges.sort_by(|&(left_start, _), &(right_start, _)| {
        let left_key = tree.path(left_start);
        let right_key = tree.path(right_start);
        left_key.to_string_lossy().cmp(&right_key.to_string_lossy())
    });
    ranges
}

fn compute_seed_cutoff(
    tree: &MftTree,
    ranges: &[(usize, usize)],
    compiled: &CompiledQuery,
    scope: &ScopeAndHistory,
    limit: usize,
) -> Option<(u64, String)> {
    let node_count = tree.nodes.len();
    if node_count <= limit.saturating_mul(2) {
        return None;
    }
    let sample_budget = limit.saturating_mul(4).clamp(256, 1024);
    let mut sampled = Vec::with_capacity(sample_budget);
    let mut seen = HashSet::with_capacity(sample_budget);
    let per_range = (sample_budget / ranges.len().max(1)).clamp(1, 64);
    for &(start, end) in ranges {
        let take = (end - start).min(per_range);
        for index in start..start + take {
            if seen.insert(index) {
                sampled.push(index);
            }
        }
    }
    if sampled.len() < sample_budget {
        let remaining = sample_budget - sampled.len();
        let step = (node_count / remaining).max(1);
        let mut cursor = 0usize;
        while cursor < node_count && sampled.len() < sample_budget {
            if seen.insert(cursor) {
                sampled.push(cursor);
            }
            cursor = cursor.saturating_add(step);
        }
    }
    let mut seed_heap = TopK::new(limit, None);
    let mut norm_buf = String::new();
    let mut lower_buf = String::new();
    let mut chars_buf = Vec::new();
    for index in sampled {
        let node = &tree.nodes[index];
        let is_directory = node.flags & 1 != 0;
        if !compiled.matches_meta(node.logical_size, node.modified_time_ns100, is_directory) {
            continue;
        }
        let name_bytes = raw_name_bytes(tree, index);
        let mut lower_ready = false;
        let Some(name_score) = compiled.score_name_and_ext(
            name_bytes,
            is_directory,
            &mut lower_buf,
            &mut lower_ready,
            &mut chars_buf,
        ) else {
            continue;
        };
        let path = tree.path(index).to_string_lossy().into_owned();
        normalize_path_into(&path, &mut norm_buf);
        if !scope.allows_path(&norm_buf) {
            continue;
        }
        let Some(path_score) = compiled.score_path(&norm_buf, &mut chars_buf) else {
            continue;
        };
        let score = name_score
            .saturating_add(path_score)
            .saturating_add(scope.history_bonus(&norm_buf));
        if seed_heap.would_accept(score, &path) {
            seed_heap.push(SearchResult {
                path,
                name: String::new(),
                logical_size: 0,
                allocated_size: 0,
                is_directory,
                score,
            });
        }
    }
    seed_heap
        .cutoff()
        .map(|(score, path, _)| (score, path.to_owned()))
}

#[derive(Default)]
struct EvalScratch {
    lower_buf: String,
    lower_ready: bool,
    norm_buf: String,
    chars_buf: Vec<char>,
    path_buf: String,
}

enum ParentCheck {
    Skip,
    Broken,
    UsePathBuf,
    FallbackTreePath,
}

impl DirPruner {
    fn check_parent(
        &mut self,
        tree: &MftTree,
        scope: &ScopeAndHistory,
        top_k: &TopK,
        node_index: usize,
        scratch: &mut EvalScratch,
    ) -> ParentCheck {
        let parent = tree.nodes[node_index].parent_index;
        let name_bytes = raw_name_bytes(tree, node_index);
        if parent == u32::MAX
            || (parent as usize) >= tree.nodes.len()
            || may_escape_parent_prefix(name_bytes)
        {
            return ParentCheck::FallbackTreePath;
        }
        let mut p_state = self.states[parent as usize];
        if p_state == STATE_UNKNOWN {
            p_state = self.resolve_dir(tree, scope, top_k, parent, &mut scratch.norm_buf);
        } else if p_state == STATE_ACTIVE {
            p_state = self.refresh_active_dir(parent, top_k);
        }
        match p_state {
            STATE_PRUNED => ParentCheck::Skip,
            STATE_HISTORY_ONLY => {
                if !scope.maybe_history_name(
                    name_bytes,
                    &mut scratch.lower_buf,
                    &mut scratch.lower_ready,
                ) {
                    return ParentCheck::Skip;
                }
                if is_fast_component(name_bytes)
                    && let Some(dir) = self.history_dirs.get(&parent)
                    && let Ok(name) = std::str::from_utf8(name_bytes)
                {
                    scratch.path_buf.clear();
                    scratch
                        .path_buf
                        .reserve(dir.child_prefix.len() + name.len());
                    scratch.path_buf.push_str(&dir.child_prefix);
                    scratch.path_buf.push_str(name);
                    return ParentCheck::UsePathBuf;
                }
                ParentCheck::FallbackTreePath
            }
            STATE_BROKEN => ParentCheck::Broken,
            STATE_ACTIVE => {
                if is_fast_component(name_bytes)
                    && let Some(dir) = self.active_dirs.get(&parent)
                {
                    if self.allow_cutoff_prune
                        && let Some((cut_score, cut_path, from_heap)) = top_k.cutoff()
                    {
                        let maybe_hist = dir.has_history
                            && scope.maybe_history_name(
                                name_bytes,
                                &mut scratch.lower_buf,
                                &mut scratch.lower_ready,
                            );
                        if !maybe_hist {
                            if cut_score > 0 {
                                return ParentCheck::Skip;
                            }
                            if cut_path.starts_with(&dir.child_prefix) {
                                let cut_rem = &cut_path.as_bytes()[dir.child_prefix.len()..];
                                let skip = if from_heap {
                                    name_bytes >= cut_rem
                                } else {
                                    name_bytes > cut_rem
                                };
                                if skip {
                                    return ParentCheck::Skip;
                                }
                            } else if dir.child_prefix.as_str() >= cut_path {
                                return ParentCheck::Skip;
                            }
                        }
                    }
                    if let Ok(name) = std::str::from_utf8(name_bytes) {
                        scratch.path_buf.clear();
                        scratch
                            .path_buf
                            .reserve(dir.child_prefix.len() + name.len());
                        scratch.path_buf.push_str(&dir.child_prefix);
                        scratch.path_buf.push_str(name);
                        return ParentCheck::UsePathBuf;
                    }
                }
                ParentCheck::FallbackTreePath
            }
            _ => ParentCheck::FallbackTreePath,
        }
    }
}

const PARALLEL_MIN_NODES: usize = 65_536;
const PARALLEL_MAX_WORKERS: usize = 4;
const PARALLEL_CHUNK_SIZE: usize = CANCEL_CHECK_INTERVAL * 4;

enum SparseDirEntry {
    Broken,
    Pruned,
    Active(String),
}

struct SparseDirCache {
    dirs: HashMap<u32, SparseDirEntry>,
    chain: Vec<u32>,
}

impl SparseDirCache {
    fn new() -> Self {
        Self {
            dirs: HashMap::new(),
            chain: Vec::with_capacity(32),
        }
    }

    fn resolve_dir(
        &mut self,
        tree: &MftTree,
        scope: &ScopeAndHistory,
        start: u32,
        norm_buf: &mut String,
    ) -> Option<&SparseDirEntry> {
        const MAX_CHAIN_DEPTH: usize = 64;
        let node_count = tree.nodes.len();
        // Each search worker keeps its own paths. Bound their combined footprint on broad scans.
        const CACHED_DIRECTORIES_PER_WORKER: usize = 4096;
        if self.dirs.len() >= CACHED_DIRECTORIES_PER_WORKER && !self.dirs.contains_key(&start) {
            self.dirs.clear();
        }
        self.chain.clear();
        let mut current = start;
        let anchor = loop {
            let current_idx = current as usize;
            if current_idx >= node_count {
                for &node_id in &self.chain {
                    self.dirs.insert(node_id, SparseDirEntry::Broken);
                }
                return self.dirs.get(&start);
            }
            if self.dirs.contains_key(&current) {
                break Some(current);
            }
            if self.chain.contains(&current) {
                for &node_id in &self.chain {
                    self.dirs.insert(node_id, SparseDirEntry::Broken);
                }
                return self.dirs.get(&start);
            }
            if self.chain.len() >= MAX_CHAIN_DEPTH {
                return None;
            }
            self.chain.push(current);
            let parent = tree.nodes[current_idx].parent_index;
            if parent == u32::MAX {
                break None;
            }
            current = parent;
        };

        enum Mode {
            Root,
            Active(u32),
            Pruned,
            Broken,
        }

        let mut mode = match anchor {
            None => Mode::Root,
            Some(anchor_id) => match self.dirs.get(&anchor_id) {
                Some(SparseDirEntry::Active(_)) => Mode::Active(anchor_id),
                Some(SparseDirEntry::Pruned) => Mode::Pruned,
                _ => Mode::Broken,
            },
        };

        while let Some(dir) = self.chain.pop() {
            let dir_idx = dir as usize;
            let name_bytes = raw_name_bytes(tree, dir_idx);
            match mode {
                Mode::Broken => {
                    self.dirs.insert(dir, SparseDirEntry::Broken);
                }
                Mode::Pruned if !may_escape_parent_prefix(name_bytes) => {
                    self.dirs.insert(dir, SparseDirEntry::Pruned);
                }
                _ => {
                    let raw_path = match mode {
                        Mode::Active(parent_id) if is_fast_component(name_bytes) => {
                            if let Some(SparseDirEntry::Active(parent_prefix)) =
                                self.dirs.get(&parent_id)
                            {
                                let name = std::str::from_utf8(name_bytes).unwrap_or("");
                                let mut combined =
                                    String::with_capacity(parent_prefix.len() + name.len());
                                combined.push_str(parent_prefix);
                                combined.push_str(name);
                                combined
                            } else {
                                tree.path(dir_idx).to_string_lossy().into_owned()
                            }
                        }
                        _ => tree.path(dir_idx).to_string_lossy().into_owned(),
                    };
                    let child_prefix = dir_child_prefix(&raw_path);
                    normalize_path_into(&raw_path, norm_buf);
                    let can_prune = child_prefix.ends_with(['\\', '/']) && !norm_buf.is_empty();
                    if can_prune && scope.subtree_excluded(norm_buf) {
                        self.dirs.insert(dir, SparseDirEntry::Pruned);
                        mode = Mode::Pruned;
                    } else {
                        self.dirs.insert(dir, SparseDirEntry::Active(child_prefix));
                        mode = Mode::Active(dir);
                    }
                }
            }
        }
        self.dirs.get(&start)
    }

    fn check_parent(
        &mut self,
        tree: &MftTree,
        scope: &ScopeAndHistory,
        node_index: usize,
        scratch: &mut EvalScratch,
    ) -> ParentCheck {
        let parent = tree.nodes[node_index].parent_index;
        let name_bytes = raw_name_bytes(tree, node_index);
        if parent == u32::MAX
            || (parent as usize) >= tree.nodes.len()
            || may_escape_parent_prefix(name_bytes)
        {
            return ParentCheck::FallbackTreePath;
        }
        let entry = if self.dirs.contains_key(&parent) {
            self.dirs.get(&parent)
        } else {
            self.resolve_dir(tree, scope, parent, &mut scratch.norm_buf)
        };
        match entry {
            Some(SparseDirEntry::Pruned) => ParentCheck::Skip,
            Some(SparseDirEntry::Broken) => ParentCheck::Broken,
            Some(SparseDirEntry::Active(child_prefix)) => {
                if is_fast_component(name_bytes)
                    && let Ok(name) = std::str::from_utf8(name_bytes)
                {
                    scratch.path_buf.clear();
                    scratch.path_buf.reserve(child_prefix.len() + name.len());
                    scratch.path_buf.push_str(child_prefix);
                    scratch.path_buf.push_str(name);
                    return ParentCheck::UsePathBuf;
                }
                ParentCheck::FallbackTreePath
            }
            None => ParentCheck::FallbackTreePath,
        }
    }
}

struct ParallelScanCtx<'a> {
    tree: &'a MftTree,
    compiled: &'a CompiledQuery,
    scope: &'a ScopeAndHistory,
    chunks: &'a [(usize, usize)],
    limit: usize,
    next_chunk: AtomicUsize,
    cancel_flag: AtomicBool,
    global_cut_score: AtomicU64,
}

fn build_scan_chunks(ranges: &[(usize, usize)], chunk_size: usize) -> Vec<(usize, usize)> {
    let total: usize = ranges.iter().map(|&(start, end)| end - start).sum();
    let mut chunks = Vec::with_capacity(total.div_ceil(chunk_size));
    for &(start, end) in ranges {
        let mut cursor = start;
        while cursor < end {
            let next = cursor.saturating_add(chunk_size).min(end);
            chunks.push((cursor, next));
            cursor = next;
        }
    }
    chunks
}

fn scan_chunks_worker<F: FnMut() -> bool>(
    ctx: &ParallelScanCtx<'_>,
    mut pending_first: Option<usize>,
    mut cancel_check: Option<&mut F>,
) -> Option<TopK> {
    let mut top_k = TopK::new(ctx.limit, None);
    let mut dir_cache: Option<SparseDirCache> = None;
    let mut scratch = EvalScratch::default();
    let mut visited = 0usize;
    let mut path_eval_hits = 0usize;
    let mut published_cut = 0u64;

    loop {
        if ctx.cancel_flag.load(AtomicOrdering::Relaxed) {
            return None;
        }
        let chunk_idx = pending_first
            .take()
            .unwrap_or_else(|| ctx.next_chunk.fetch_add(1, AtomicOrdering::Relaxed));
        let Some(&(start, end)) = ctx.chunks.get(chunk_idx) else {
            break;
        };

        for index in start..end {
            if visited != 0 && visited.is_multiple_of(CANCEL_CHECK_INTERVAL) {
                if let Some(check) = cancel_check.as_mut() {
                    if check() {
                        ctx.cancel_flag.store(true, AtomicOrdering::Relaxed);
                        return None;
                    }
                } else if ctx.cancel_flag.load(AtomicOrdering::Relaxed) {
                    return None;
                }
            }
            visited += 1;

            let node = &ctx.tree.nodes[index];
            let is_directory = node.flags & 1 != 0;
            if !ctx
                .compiled
                .matches_meta(node.logical_size, node.modified_time_ns100, is_directory)
            {
                continue;
            }

            let name_bytes = raw_name_bytes(ctx.tree, index);
            scratch.lower_ready = false;

            let Some(name_score) = ctx.compiled.score_name_and_ext(
                name_bytes,
                is_directory,
                &mut scratch.lower_buf,
                &mut scratch.lower_ready,
                &mut scratch.chars_buf,
            ) else {
                continue;
            };

            let upper_score = name_score.saturating_add(ctx.compiled.max_path_score);
            let local_cut = top_k.cutoff().map_or(0, |(score, _, _)| score);
            let cut_score = local_cut.max(ctx.global_cut_score.load(AtomicOrdering::Relaxed));
            if upper_score < cut_score
                && !ctx.scope.maybe_history_name(
                    name_bytes,
                    &mut scratch.lower_buf,
                    &mut scratch.lower_ready,
                )
            {
                continue;
            }

            path_eval_hits += 1;
            if dir_cache.is_none() && path_eval_hits > 64 {
                dir_cache = Some(SparseDirCache::new());
            }
            let parent_check = if let Some(cache) = dir_cache.as_mut() {
                cache.check_parent(ctx.tree, ctx.scope, index, &mut scratch)
            } else {
                ParentCheck::FallbackTreePath
            };

            match parent_check {
                ParentCheck::Skip => continue,
                ParentCheck::Broken => scratch.path_buf.clear(),
                ParentCheck::UsePathBuf => {}
                ParentCheck::FallbackTreePath => {
                    scratch.path_buf.clear();
                    scratch
                        .path_buf
                        .push_str(&ctx.tree.path(index).to_string_lossy());
                }
            }

            if ctx.compiled.zero_query_score
                && !top_k.would_accept(0, &scratch.path_buf)
                && !ctx.scope.maybe_history_name(
                    name_bytes,
                    &mut scratch.lower_buf,
                    &mut scratch.lower_ready,
                )
            {
                continue;
            }

            normalize_path_into(&scratch.path_buf, &mut scratch.norm_buf);
            if !ctx.scope.allows_path(&scratch.norm_buf) {
                continue;
            }
            let Some(path_score) = ctx
                .compiled
                .score_path(&scratch.norm_buf, &mut scratch.chars_buf)
            else {
                continue;
            };
            let score = name_score
                .saturating_add(path_score)
                .saturating_add(ctx.scope.history_bonus(&scratch.norm_buf));
            if top_k.would_accept(score, &scratch.path_buf) {
                top_k.push(SearchResult {
                    path: scratch.path_buf.clone(),
                    name: ctx.tree.name(index).to_owned(),
                    logical_size: node.logical_size,
                    allocated_size: node.allocated_size,
                    is_directory,
                    score,
                });
                if let Some((new_cut, _, true)) = top_k.cutoff()
                    && new_cut > published_cut
                {
                    published_cut = new_cut;
                    ctx.global_cut_score
                        .fetch_max(new_cut, AtomicOrdering::Relaxed);
                }
            }
        }
    }

    Some(top_k)
}

fn query_parsed_parallel(
    ctx: &ParallelScanCtx<'_>,
    workers: usize,
    mut cancelled: impl FnMut() -> bool,
) -> Option<Vec<SearchResult>> {
    let (main_top_k, worker_top_ks) = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers.saturating_sub(1));
        for _ in 1..workers {
            handles.push(s.spawn(|| scan_chunks_worker(ctx, None, None::<&mut fn() -> bool>)));
        }

        let main_top_k = scan_chunks_worker(ctx, Some(0), Some(&mut cancelled));

        let mut results = Vec::with_capacity(handles.len());
        let mut panic_payload = None;
        for handle in handles {
            match handle.join() {
                Ok(top_k) => results.push(top_k),
                Err(payload) => {
                    panic_payload.get_or_insert(payload);
                }
            }
        }
        if let Some(payload) = panic_payload {
            std::panic::resume_unwind(payload);
        }
        (main_top_k, results)
    });

    if ctx.cancel_flag.load(AtomicOrdering::Relaxed) {
        return None;
    }

    let mut merged = main_top_k?;
    for worker_top_k in worker_top_ks.into_iter().flatten() {
        for entry in worker_top_k.heap {
            merged.push(entry.0);
        }
    }
    Some(merged.into_sorted())
}

fn query_parsed(
    tree: &MftTree,
    config: &FileSearchConfig,
    query: Query,
    limit: usize,
    history: &HashMap<String, u64>,
    mut cancelled: impl FnMut() -> bool,
) -> Option<Vec<SearchResult>> {
    if limit == 0 {
        return Some(Vec::new());
    }
    let node_count = tree.nodes.len();
    if node_count == 0 {
        return Some(Vec::new());
    }
    let scope = ScopeAndHistory::new(config, history);
    let compiled = CompiledQuery::compile(query, node_count, limit);
    let ranges = volume_scan_ranges(tree);

    let use_parallel = !compiled.eager_dir_prune
        && node_count >= PARALLEL_MIN_NODES
        && (!compiled.name_terms.is_empty()
            || !compiled.ext_terms.is_empty()
            || !compiled.path_terms.is_empty());
    if use_parallel {
        let chunks = build_scan_chunks(&ranges, PARALLEL_CHUNK_SIZE);
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(PARALLEL_MAX_WORKERS)
            .min(chunks.len());
        if workers > 1 {
            let ctx = ParallelScanCtx {
                tree,
                compiled: &compiled,
                scope: &scope,
                chunks: &chunks,
                limit,
                next_chunk: AtomicUsize::new(1),
                cancel_flag: AtomicBool::new(false),
                global_cut_score: AtomicU64::new(0),
            };
            return query_parsed_parallel(&ctx, workers, cancelled);
        }
    }

    let seed_cutoff = if compiled.eager_dir_prune {
        compute_seed_cutoff(tree, &ranges, &compiled, &scope, limit)
    } else {
        None
    };
    let mut top_k = TopK::new(limit, seed_cutoff);
    let mut pruner = if compiled.eager_dir_prune {
        Some(DirPruner::new(node_count, compiled.zero_query_score))
    } else {
        None
    };
    let mut scratch = EvalScratch::default();
    let mut visited = 0usize;
    let mut path_eval_hits = 0usize;

    for (start, end) in ranges {
        for index in start..end {
            if visited != 0 && visited.is_multiple_of(CANCEL_CHECK_INTERVAL) && cancelled() {
                return None;
            }
            visited += 1;

            let node = &tree.nodes[index];
            let is_directory = node.flags & 1 != 0;
            if !compiled.matches_meta(node.logical_size, node.modified_time_ns100, is_directory) {
                continue;
            }

            let name_bytes = raw_name_bytes(tree, index);
            scratch.lower_ready = false;

            let mut parent_check = ParentCheck::FallbackTreePath;
            if compiled.eager_dir_prune
                && let Some(dir_pruner) = pruner.as_mut()
            {
                parent_check = dir_pruner.check_parent(tree, &scope, &top_k, index, &mut scratch);
                if matches!(parent_check, ParentCheck::Skip) {
                    continue;
                }
            }

            let Some(name_score) = compiled.score_name_and_ext(
                name_bytes,
                is_directory,
                &mut scratch.lower_buf,
                &mut scratch.lower_ready,
                &mut scratch.chars_buf,
            ) else {
                continue;
            };

            if !compiled.eager_dir_prune {
                let upper_score = name_score.saturating_add(compiled.max_path_score);
                if let Some((cut_score, _, _)) = top_k.cutoff()
                    && upper_score < cut_score
                    && !scope.maybe_history_name(
                        name_bytes,
                        &mut scratch.lower_buf,
                        &mut scratch.lower_ready,
                    )
                {
                    continue;
                }
                path_eval_hits += 1;
                if pruner.is_none()
                    && path_eval_hits > limit.saturating_mul(2).max(128)
                    && node_count > limit.saturating_mul(4)
                {
                    pruner = Some(DirPruner::new(node_count, compiled.zero_query_score));
                }
                if let Some(dir_pruner) = pruner.as_mut() {
                    parent_check =
                        dir_pruner.check_parent(tree, &scope, &top_k, index, &mut scratch);
                    if matches!(parent_check, ParentCheck::Skip) {
                        continue;
                    }
                }
            }

            match parent_check {
                ParentCheck::Skip => continue,
                ParentCheck::Broken => scratch.path_buf.clear(),
                ParentCheck::UsePathBuf => {}
                ParentCheck::FallbackTreePath => {
                    scratch.path_buf.clear();
                    scratch
                        .path_buf
                        .push_str(&tree.path(index).to_string_lossy());
                }
            }

            normalize_path_into(&scratch.path_buf, &mut scratch.norm_buf);
            if !scope.allows_path(&scratch.norm_buf) {
                continue;
            }
            let Some(path_score) = compiled.score_path(&scratch.norm_buf, &mut scratch.chars_buf)
            else {
                continue;
            };
            let score = name_score
                .saturating_add(path_score)
                .saturating_add(scope.history_bonus(&scratch.norm_buf));
            if top_k.would_accept(score, &scratch.path_buf) {
                top_k.push(SearchResult {
                    path: scratch.path_buf.clone(),
                    name: tree.name(index).to_owned(),
                    logical_size: node.logical_size,
                    allocated_size: node.allocated_size,
                    is_directory,
                    score,
                });
            }
        }
    }

    Some(top_k.into_sorted())
}

const IPC_REPLY: u32 = 0x4f52424d;
const IPC_REQUEST_FLAGS: u32 = 0x4 | 0x10;

// Public Everything SDK QUERY2W: seven DWORDs, then NUL-terminated UTF-16.
fn ipc_query(reply_hwnd: u32, query: &str, limit: usize) -> Result<Vec<u8>, String> {
    if query.contains('\0') {
        return Err("Search query contains a NUL character".into());
    }
    let max_results =
        u32::try_from(limit).map_err(|_| "Everything result limit exceeds u32".to_owned())?;
    let mut bytes = Vec::new();
    for field in [
        reply_hwnd,
        IPC_REPLY,
        0,
        0,
        max_results,
        IPC_REQUEST_FLAGS,
        1,
    ] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    for character in query.encode_utf16().chain(Some(0)) {
        bytes.extend_from_slice(&character.to_le_bytes());
    }
    u32::try_from(bytes.len()).map_err(|_| "Everything query is too large".to_owned())?;
    Ok(bytes)
}

fn ipc_results(bytes: &[u8], limit: usize) -> Result<Vec<SearchResult>, String> {
    fn word(bytes: &[u8], offset: usize) -> Result<u32, String> {
        let data = bytes
            .get(offset..offset + 4)
            .ok_or("Truncated Everything reply")?;
        Ok(u32::from_le_bytes(
            data.try_into().map_err(|_| "Invalid Everything DWORD")?,
        ))
    }
    if bytes.len() < 20 {
        return Err("Truncated Everything list header".into());
    }
    let total = word(bytes, 0)?;
    let offset = word(bytes, 8)?;
    let count = word(bytes, 4)? as usize;
    if u64::from(offset) + count as u64 > u64::from(total) {
        return Err("Invalid Everything result range".into());
    }
    let flags = word(bytes, 12)?;
    if flags != IPC_REQUEST_FLAGS {
        return Err(format!("Unexpected Everything reply fields: {flags:#x}"));
    }
    let data_start = count
        .checked_mul(8)
        .and_then(|n| n.checked_add(20))
        .ok_or("Everything result count overflow")?;
    if data_start > bytes.len() || count > limit {
        return Err("Invalid Everything result count".into());
    }
    let mut results = Vec::with_capacity(count);
    for index in 0..count {
        let item_flags = word(bytes, 20 + index * 8)?;
        let offset = word(bytes, 24 + index * 8)? as usize;
        if offset < data_start {
            return Err("Invalid Everything data offset".into());
        }
        let length = word(bytes, offset)? as usize;
        let end = length
            .checked_mul(2)
            .and_then(|n| n.checked_add(offset + 4))
            .ok_or("Everything string length overflow")?;
        let name_bytes = bytes
            .get(offset + 4..end)
            .ok_or("Truncated Everything filename")?;
        if bytes.get(end..end + 2) != Some(&[0, 0][..]) {
            return Err("Everything filename is not NUL-terminated".into());
        }
        let utf16: Vec<_> = name_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect();
        let path = String::from_utf16_lossy(&utf16);
        let size_bytes = bytes
            .get(end + 2..end + 10)
            .ok_or("Truncated Everything file size")?;
        let size = i64::from_le_bytes(
            size_bytes
                .try_into()
                .map_err(|_| "Invalid Everything size")?,
        );
        let name = path
            .trim_end_matches(['\\', '/'])
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&path)
            .to_owned();
        results.push(SearchResult {
            path,
            name,
            logical_size: size.max(0) as u64,
            allocated_size: 0,
            is_directory: item_flags & 7 != 0,
            score: 0,
        });
    }
    Ok(results)
}

pub fn query_everything(
    config: &FileSearchConfig,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchResult>, String> {
    // A dedicated short-lived thread owns the hidden window and pumps only its messages.
    // This also keeps synchronous WM_COPYDATA reentrancy out of the application's UI thread.
    let config = config.clone();
    let query = query.to_owned();
    std::thread::Builder::new()
        .name("orbment-everything-query".into())
        .spawn(move || everything::query(&config, &query, limit))
        .map_err(|e| format!("Start Everything IPC thread: {e}"))?
        .join()
        .map_err(|_| "Everything IPC thread panicked".to_owned())?
}

mod everything {
    use super::*;
    use std::{
        cell::RefCell,
        ffi::c_void,
        path::PathBuf,
        process::Command,
        sync::LazyLock,
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
            System::{DataExchange::COPYDATASTRUCT, LibraryLoader::GetModuleHandleW},
            UI::WindowsAndMessaging::*,
        },
        core::{PCWSTR, w},
    };

    struct Reply {
        limit: usize,
        result: RefCell<Option<Result<Vec<SearchResult>, String>>>,
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            if message == WM_NCCREATE {
                let create = &*(lparam.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            }
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Reply;
            if message == WM_COPYDATA && !state.is_null() && lparam.0 != 0 {
                let state = &*state;
                let data = &*(lparam.0 as *const COPYDATASTRUCT);
                if data.dwData != IPC_REPLY as usize {
                    return LRESULT(0);
                }
                if data.lpData.is_null() || data.cbData > 64 * 1024 * 1024 {
                    *state.result.borrow_mut() =
                        Some(Err("Invalid Everything reply buffer".into()));
                    return LRESULT(0);
                }
                let bytes =
                    std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize);
                *state.result.borrow_mut() = Some(ipc_results(bytes, state.limit));
                return LRESULT(1);
            }
            if message == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
    }

    struct ReplyWindow(HWND);
    impl Drop for ReplyWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    fn discover_window() -> Option<HWND> {
        unsafe {
            FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION"), PCWSTR::null())
                .ok()
                .or_else(|| {
                    FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)"), PCWSTR::null()).ok()
                })
        }
    }

    fn discover_executable(config: &FileSearchConfig) -> Result<PathBuf, String> {
        if !config.everything_exe_path.trim().is_empty() {
            let path = PathBuf::from(&config.everything_exe_path);
            return if path.is_file() {
                Ok(path)
            } else {
                Err(format!(
                    "Everything executable not found: {}",
                    path.display()
                ))
            };
        }
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            candidates.push(parent.join("Everything.exe"));
        }
        for variable in [
            "ProgramW6432",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "LOCALAPPDATA",
        ] {
            if let Some(root) = std::env::var_os(variable) {
                for relative in [
                    "Everything/Everything.exe",
                    "Everything 1.5a/Everything.exe",
                    "Programs/Everything/Everything.exe",
                ] {
                    candidates.push(PathBuf::from(&root).join(relative));
                }
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            candidates.extend(
                std::env::split_paths(&paths)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("Everything.exe")),
            );
        }
        candidates
            .into_iter()
            .find(|path| path.is_file())
            .ok_or_else(|| "Everything not found; set file_search.everything_exe_path".into())
    }

    fn server(config: &FileSearchConfig, deadline: Instant) -> Result<HWND, String> {
        if let Some(hwnd) = discover_window() {
            return Ok(hwnd);
        }
        if !config.auto_spawn_headless {
            return Err("Everything is not running and automatic startup is disabled".into());
        }
        let executable = discover_executable(config)?;
        let mut child = Command::new(&executable)
            .arg("-startup")
            .spawn()
            .map_err(|e| format!("Start {}: {e}", executable.display()))?;
        while Instant::now() < deadline {
            if let Some(hwnd) = discover_window() {
                return Ok(hwnd);
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("Wait for Everything startup: {e}"))?
                && !status.success()
            {
                return Err(format!("Everything startup exited with {status}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("Timed out waiting for the Everything IPC window".into())
    }

    pub(super) fn query(
        config: &FileSearchConfig,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, String> {
        ipc_query(0, query, limit)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let sender = server(config, deadline)?;
        static CLASS: LazyLock<Result<(), String>> = LazyLock::new(|| unsafe {
            let module = GetModuleHandleW(None).map_err(|e| format!("Get IPC module: {e}"))?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: HINSTANCE(module.0),
                lpszClassName: w!("Orbment.EverythingReply"),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                Err(format!(
                    "Register Everything reply window: {}",
                    windows::core::Error::from_win32()
                ))
            } else {
                Ok(())
            }
        });
        CLASS.clone()?;
        let state = Box::new(Reply {
            limit,
            result: RefCell::new(None),
        });
        let window = unsafe {
            let module = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            ReplyWindow(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    w!("Orbment.EverythingReply"),
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(HINSTANCE(module.0)),
                    Some((&*state as *const Reply).cast::<c_void>()),
                )
                .map_err(|e| format!("Create Everything reply window: {e}"))?,
            )
        };
        unsafe {
            for message in [WM_COPYDATA, WM_DROPFILES, 0x0049] {
                ChangeWindowMessageFilterEx(window.0, message, MSGFLT_ALLOW, None)
                    .map_err(|e| format!("Allow Everything IPC through UIPI: {e}"))?;
            }
        }
        let payload = ipc_query(window.0.0 as usize as u32, query, limit)?;
        let data = COPYDATASTRUCT {
            dwData: 18,
            cbData: payload.len() as u32,
            lpData: payload.as_ptr().cast::<c_void>() as *mut c_void,
        };
        let mut accepted = 0usize;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        if remaining == 0 {
            return Err("Everything query timed out".into());
        }
        let sent = unsafe {
            SendMessageTimeoutW(
                sender,
                WM_COPYDATA,
                WPARAM(window.0.0 as usize),
                LPARAM((&data as *const COPYDATASTRUCT) as isize),
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                remaining,
                Some(&mut accepted),
            )
        };
        if sent.0 == 0 {
            return Err(format!(
                "Send Everything query: {}",
                windows::core::Error::from_win32()
            ));
        }
        if accepted == 0 {
            return Err(
                "Everything rejected the IPC query (requires Everything 1.4.1 or later)".into(),
            );
        }
        loop {
            if let Some(result) = state.result.borrow_mut().take() {
                return result;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Everything query timed out".into());
            }
            unsafe {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, Some(window.0), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                if state.result.borrow().is_some() {
                    continue;
                }
                let wait = MsgWaitForMultipleObjectsEx(
                    None,
                    remaining.as_millis().min(u128::from(u32::MAX)) as u32,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
                if wait.0 == u32::MAX {
                    return Err(format!(
                        "Wait for Everything reply: {}",
                        windows::core::Error::from_win32()
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn restricted_query_rejects_metadata_and_unbounded_input() {
        for text in ["", "  ", "size:>4KB", "file: dm:today", "!size:5", "x\ny"] {
            assert!(super::validate_name_search(text, 10).is_err());
        }
        assert!(NameSearch::parse(&"中".repeat(257), 10).is_err());
        assert!(NameSearch::parse(&"中".repeat(256), 10).is_ok());
        assert!(super::validate_name_search("*.rs", 0).is_err());
        assert!(super::validate_name_search("*.rs", 101).is_err());
        assert!(super::validate_name_search(r"D:\example ext:rs;md !target", 20).is_ok());
    }

    #[test]
    fn top_k_search_matches_full_order_and_mixed_path_terms() {
        use crate::mft_engine::{MftNode, MftTree};
        let mut tree = MftTree::default();
        for i in (0..=320).rev() {
            let root = i == 320;
            let name = if root {
                r"D:\".to_string()
            } else {
                format!("样例-{i:04}.txt")
            };
            tree.nodes.push(MftNode {
                parent_index: if root { u32::MAX } else { 0 },
                name_offset: tree.strings.len() as u32,
                name_len: name.len() as u16,
                flags: u16::from(root),
                ..Default::default()
            });
            tree.strings.extend_from_slice(name.as_bytes());
        }
        let history = std::collections::HashMap::from([(r"D:\样例-0300.txt".to_string(), 2)]);
        let run = |limit| {
            super::query_builtin(
                &tree,
                &Default::default(),
                r"D:\ 样例 ext:txt !-0001",
                limit,
                &history,
            )
            .unwrap()
        };
        let names = NameSearch::parse(r#""样例-0300" ext:txt"#, 1)
            .unwrap()
            .execute(&tree, &Default::default())
            .unwrap();
        assert_eq!(names[0].name, "样例-0300.txt");
        let full = run(500);
        let short = run(7);
        assert_eq!(full.len(), 319);
        assert_eq!(short.len(), 7);
        assert_eq!(short[0].name, "样例-0300.txt");
        for (expected, actual) in full.iter().zip(short) {
            assert_eq!(expected.path, actual.path);
            assert_eq!(expected.score, actual.score);
        }
    }

    #[test]
    fn cancellable_builtin_stops_in_flight_scan_and_matches_uncancelled_results() {
        use crate::mft_engine::{MftNode, MftTree};
        let mut tree = MftTree::default();
        let total_files = CANCEL_CHECK_INTERVAL * 3 + 17;
        let root_name = r"D:\";
        tree.nodes.push(MftNode {
            parent_index: u32::MAX,
            name_offset: 0,
            name_len: root_name.len() as u16,
            flags: 1,
            ..Default::default()
        });
        tree.strings.extend_from_slice(root_name.as_bytes());
        for i in (0..total_files).rev() {
            let name = format!("样例-{i:05}.txt");
            tree.nodes.push(MftNode {
                parent_index: 0,
                name_offset: tree.strings.len() as u32,
                name_len: name.len() as u16,
                logical_size: i as u64,
                allocated_size: 4096,
                ..Default::default()
            });
            tree.strings.extend_from_slice(name.as_bytes());
        }
        let config = FileSearchConfig::default();
        let history = HashMap::from([(r"D:\样例-04200.txt".to_string(), 3)]);
        for query in ["", r"D:\ 样例 ext:txt !-00001"] {
            let expected = query_builtin(&tree, &config, query, 100, &history).unwrap();
            let mut checks = 0usize;
            let actual = query_builtin_cancellable(&tree, &config, query, 100, &history, || {
                checks += 1;
                false
            })
            .unwrap()
            .unwrap();
            assert_eq!(checks, 1 + (tree.nodes.len() - 1) / CANCEL_CHECK_INTERVAL);
            assert_eq!(actual.len(), expected.len());
            for (lhs, rhs) in actual.iter().zip(&expected) {
                assert_eq!(lhs.path, rhs.path);
                assert_eq!(lhs.name, rhs.name);
                assert_eq!(lhs.logical_size, rhs.logical_size);
                assert_eq!(lhs.allocated_size, rhs.allocated_size);
                assert_eq!(lhs.is_directory, rhs.is_directory);
                assert_eq!(lhs.score, rhs.score);
            }
        }
        // Interrupt an already running empty-query scan on the second check (after first batch).
        let search_events = std::sync::Mutex::new(0usize);
        let mut checks = 0usize;
        let interrupted = query_builtin_cancellable(&tree, &config, "", 100, &history, || {
            checks += 1;
            if checks == 2 {
                *search_events.lock().unwrap() = 1;
            }
            *search_events.lock().unwrap() != 0
        })
        .unwrap();
        assert!(interrupted.is_none());
        assert_eq!(checks, 2);
        // Already cancelled before parsing returns Ok(None) without surfacing a syntax error.
        assert!(
            query_builtin_cancellable(&tree, &config, "\"unterminated", 100, &history, || true)
                .unwrap()
                .is_none()
        );
    }

    use super::*;

    #[test]
    fn grammar_combines_quotes_extensions_sizes_dates_and_negation() {
        let query =
            Query::parse("\"annual report\" ext:pdf;docx size:>=1.5mb dm:2024-02-29 !draft")
                .unwrap();
        let time = parse_time("2024-02-29").unwrap().min as i64;
        assert!(
            query
                .score(
                    "Annual Report.pdf",
                    "C:\\docs\\Annual Report.pdf",
                    2 << 20,
                    time,
                    false
                )
                .is_some()
        );
        assert!(
            query
                .score(
                    "Annual Report draft.pdf",
                    "C:\\docs\\Annual Report draft.pdf",
                    2 << 20,
                    time,
                    false
                )
                .is_none()
        );
        assert!(
            query
                .score(
                    "Annual Report.pdf",
                    "C:\\docs\\Annual Report.pdf",
                    100,
                    time,
                    false
                )
                .is_none()
        );
        assert!(Query::parse("dm:2023-02-29").is_err());
        assert!(Query::parse("size:3gb..1gb").is_err());
        assert!(Query::parse("\"unterminated").is_err());
        assert!(Query::parse("size:NaN").is_err());
        assert_eq!(
            parse_time("1970-01-01").unwrap().min,
            116_444_736_000_000_000
        );
    }

    #[test]
    fn wildcard_unicode_and_path_boundaries() {
        assert!(wildcard("*报?.pdf", "年报告.pdf"));
        assert!(!wildcard("*.pdf", "a.pdf.bak"));
        assert!(wildcard("a*b?c", "axybzc"));
        assert!(within_path(&normalized_path("C:/foo/bar.txt"), "c:\\foo"));
        assert!(!within_path("c:\\foobar\\x", "c:\\foo"));
        assert_eq!(normalized_path("\\\\?\\C:\\Foo\\"), "c:\\foo");
        assert_eq!(
            normalized_path("\\\\?\\UNC\\Server\\Share\\"),
            "\\\\server\\share"
        );
    }

    #[test]
    fn builtin_preserves_alias_paths_and_applies_history_and_search_scope() {
        use crate::mft_engine::{MftNode, MftVolume};
        let mut tree = MftTree {
            volumes: Vec::new(),
            nodes: Vec::new(),
            strings: Vec::new(),
        };
        for (name, parent, frn, flags) in [
            ("C:\\", u32::MAX, 5, 1),
            ("alpha.rs", 0, 20, 8),
            ("my-alpha.rs", 0, 20, 8),
        ] {
            let name_offset = tree.strings.len() as u32;
            tree.strings.extend_from_slice(name.as_bytes());
            tree.nodes.push(MftNode {
                file_ref_number: frn,
                logical_size: 100,
                allocated_size: 4096,
                modified_time_ns100: 0,
                parent_index: parent,
                name_offset,
                name_len: name.len() as u16,
                flags,
                reserved: 0,
            });
        }
        tree.volumes.push(MftVolume {
            volume_serial: 9,
            usn_journal_id: 0,
            last_usn: 0,
            root_frn: 5,
            first_node_index: 0,
            node_count: 3,
            drive_letter: b'C' as u16,
            flags: 0,
            reserved: 0,
        });
        let mut config = FileSearchConfig {
            included_drives: vec!["C:".into()],
            ..Default::default()
        };
        let history = HashMap::from([("c:/MY-alpha.rs".into(), 2)]);
        let results = query_builtin(&tree, &config, "alpha ext:rs", 10, &history).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "my-alpha.rs");
        assert_eq!(
            query_builtin(&tree, &config, "alpha", 1, &history)
                .unwrap()
                .len(),
            1
        );
        config.exclude_paths = vec!["C:\\my-alpha.rs".into()];
        assert_eq!(
            query_builtin(&tree, &config, "alpha", 10, &history).unwrap()[0].name,
            "alpha.rs"
        );
        config.included_drives = vec!["D:".into()];
        assert!(
            query_builtin(&tree, &config, "alpha", 10, &history)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ipc_query_has_fixed_dword_header_and_utf16_payload() {
        let bytes = ipc_query(0x12345678, "中文 *.rs", 17).unwrap();
        assert_eq!(
            u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            0x12345678
        );
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 17);
        assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 0x14);
        let expected: Vec<_> = "中文 *.rs"
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(&bytes[28..], expected);
        assert!(ipc_query(0, "bad\0query", 1).is_err());
    }

    #[test]
    fn ipc_decodes_results_and_rejects_truncated_offsets() {
        let path = "C:\\资料\\report.txt";
        let utf16: Vec<_> = path.encode_utf16().collect();
        let mut bytes = Vec::new();
        for value in [1u32, 1, 0, IPC_REQUEST_FLAGS, 1, 0, 28, utf16.len() as u32] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for value in utf16.into_iter().chain(Some(0)) {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&1234i64.to_le_bytes());
        let results = ipc_results(&bytes, 1).unwrap();
        assert_eq!(results[0].path, path);
        assert_eq!(results[0].name, "report.txt");
        assert_eq!(results[0].logical_size, 1234);
        assert!(!results[0].is_directory);
        assert!(ipc_results(&bytes[..bytes.len() - 1], 1).is_err());
        bytes[24..28].copy_from_slice(&4u32.to_le_bytes());
        assert!(ipc_results(&bytes, 1).is_err());
    }

    fn reference_query_builtin(
        tree: &MftTree,
        config: &FileSearchConfig,
        query: &str,
        limit: usize,
        history: &HashMap<String, u64>,
    ) -> Result<Vec<SearchResult>, String> {
        let parsed = Query::parse(query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let included: Vec<_> = config
            .included_drives
            .iter()
            .map(|p| {
                let p = normalized_path(p);
                if p.len() == 1 { format!("{p}:") } else { p }
            })
            .collect();
        let excluded: Vec<_> = config
            .exclude_paths
            .iter()
            .map(|p| normalized_path(p))
            .collect();
        let mut normalized_history = HashMap::<String, u64>::new();
        for (path, count) in history {
            normalized_history
                .entry(normalized_path(path))
                .and_modify(|old| *old = (*old).max(*count))
                .or_insert(*count);
        }
        let mut results = Vec::new();
        for (index, node) in tree.nodes.iter().enumerate() {
            let name = tree.name(index);
            let is_directory = node.flags & 1 != 0;
            let path = tree.path(index).to_string_lossy().into_owned();
            let normalized = normalized_path(&path);
            if (!included.is_empty() && !included.iter().any(|root| within_path(&normalized, root)))
                || excluded.iter().any(|root| within_path(&normalized, root))
            {
                continue;
            }
            if let Some(score) = parsed.score(
                name,
                &path,
                node.logical_size,
                node.modified_time_ns100,
                is_directory,
            ) {
                results.push(SearchResult {
                    path,
                    name: name.to_owned(),
                    logical_size: node.logical_size,
                    allocated_size: node.allocated_size,
                    is_directory,
                    score: score.saturating_add(
                        normalized_history
                            .get(&normalized)
                            .copied()
                            .unwrap_or(0)
                            .saturating_mul(10_000),
                    ),
                });
            }
        }
        results.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        results.truncate(limit);
        Ok(results)
    }

    fn push_node(
        tree: &mut MftTree,
        parent_index: u32,
        name: &[u8],
        logical_size: u64,
        modified_time_ns100: i64,
        flags: u16,
    ) -> u32 {
        let index = tree.nodes.len() as u32;
        let name_offset = tree.strings.len() as u32;
        tree.strings.extend_from_slice(name);
        tree.nodes.push(crate::mft_engine::MftNode {
            file_ref_number: u64::from(index) + 1,
            logical_size,
            allocated_size: logical_size,
            modified_time_ns100,
            parent_index,
            name_offset,
            name_len: name.len() as u16,
            flags,
            reserved: 0,
        });
        index
    }

    fn assert_matches_reference(
        tree: &MftTree,
        config: &FileSearchConfig,
        query: &str,
        limit: usize,
        history: &HashMap<String, u64>,
    ) {
        let expected = reference_query_builtin(tree, config, query, limit, history).unwrap();
        let actual = query_builtin(tree, config, query, limit, history).unwrap();
        assert_eq!(
            actual.len(),
            expected.len(),
            "query={query:?} limit={limit}"
        );
        // Compare exact rank order by (score, path) so duplicate identical paths remain equivalent.
        let expected_keys: Vec<_> = expected
            .iter()
            .map(|r| (r.score, r.path.as_str()))
            .collect();
        let actual_keys: Vec<_> = actual.iter().map(|r| (r.score, r.path.as_str())).collect();
        assert_eq!(actual_keys, expected_keys, "query={query:?} limit={limit}");
    }

    #[test]
    fn fast_engine_matches_slow_reference_across_drives_lex_order_history_and_unicode() {
        use crate::mft_engine::MftVolume;

        let mut tree = MftTree::default();
        // Deliberately store drives out of lexicographical order: F, D, C, E.
        let drives = [
            (r"F:\", b'F'),
            (r"D:\", b'D'),
            (r"C:\", b'C'),
            (r"E:\", b'E'),
        ];
        for (drive_idx, (root_name, letter)) in drives.into_iter().enumerate() {
            let first = tree.nodes.len() as u32;
            let root = push_node(&mut tree, u32::MAX, root_name.as_bytes(), 0, 100, 1);

            // Mix directory vs file with '.', '\\', '_', uppercase, lowercase, and Unicode.
            let dir_a = push_node(&mut tree, root, b"A", 0, 200, 1);
            push_node(&mut tree, root, b"A.txt", 10, 201, 0);
            push_node(&mut tree, root, b"A_dir", 0, 202, 1);
            push_node(&mut tree, root, b"a", 0, 203, 1);
            push_node(&mut tree, dir_a, b"z.rs", 50, 204, 0);
            push_node(&mut tree, dir_a, b"Orbment.RS", 2048, 205, 0);
            // Duplicate path node (same parent and name) to test tie handling.
            push_node(&mut tree, dir_a, b"z.rs", 99, 206, 0);

            let dir_cn = push_node(&mut tree, root, "中文目录".as_bytes(), 0, 300, 1);
            push_node(
                &mut tree,
                dir_cn,
                "示例_Orbment.rs".as_bytes(),
                4096,
                301,
                0,
            );
            push_node(&mut tree, dir_cn, "文档.TXT".as_bytes(), 512, 302, 0);
            // Special Unicode case folding: Kelvin sign U+212A -> 'k', dotted I U+0130 -> "i\u{0307}",
            // and Greek final sigma U+03A3 -> U+03C2.
            push_node(&mut tree, dir_cn, "temp.\u{212A}s".as_bytes(), 64, 303, 0);
            push_node(&mut tree, dir_cn, "\u{0130}ndex.rs".as_bytes(), 64, 304, 0);
            push_node(&mut tree, dir_cn, "ΟΔΥΣΣΕΥΣ.txt".as_bytes(), 64, 305, 0);
            push_node(&mut tree, dir_cn, ".rs".as_bytes(), 16, 306, 0);

            let deep = push_node(&mut tree, root, b"Windows", 0, 400, 1);
            let sub = push_node(&mut tree, deep, b"System32", 0, 401, 1);
            for i in (0..120).rev() {
                let file_name = format!("item-{drive_idx}-{i:03}.rs");
                push_node(
                    &mut tree,
                    sub,
                    file_name.as_bytes(),
                    i as u64 * 100,
                    500 + i,
                    0,
                );
            }

            let count = tree.nodes.len() as u32 - first;
            tree.volumes.push(MftVolume {
                volume_serial: (drive_idx + 1) as u64,
                usn_journal_id: 0,
                last_usn: 0,
                root_frn: 5,
                first_node_index: first,
                node_count: count,
                drive_letter: u16::from(letter),
                flags: 0,
                reserved: 0,
            });
        }

        let history = HashMap::from([
            ("f:/windows/system32/item-0-119.rs".to_string(), 3),
            (r"\\?\E:\中文目录\文档.txt".to_string(), 2),
            (r"D:\A\".to_string(), 1),
            (r"C:\A\z.rs".to_string(), 0),
        ]);

        let configs = [
            FileSearchConfig::default(),
            FileSearchConfig {
                included_drives: vec!["D".into(), "E:".into()],
                exclude_paths: vec![r"D:\Windows".into(), r"E:\中文目录\文档.TXT".into()],
                ..Default::default()
            },
            FileSearchConfig {
                included_drives: vec![r"C:\A".into()],
                ..Default::default()
            },
        ];

        let queries = [
            "",
            "file:",
            "folder:",
            "orbment",
            "ext:rs",
            "ext:ks",
            "ext:rs;txt !item-0",
            "!windows",
            "*orb*.rs",
            "*文?.txt",
            "中文目录",
            "οδυσσευς",
            "i\u{0307}ndex",
            r"D:\A",
            r"E:\中文目录 ext:rs;txt",
            "size:>=2048",
        ];

        for config in &configs {
            for query in queries {
                for limit in [1, 7, 25, 100] {
                    assert_matches_reference(&tree, config, query, limit, &history);
                }
            }
        }
    }

    #[test]
    fn fast_engine_matches_slow_reference_with_invalid_parents_cycles_and_special_names() {
        let mut tree = MftTree::default();
        let root_c = push_node(&mut tree, u32::MAX, b"C:\\", 0, 10, 1);
        let dir_z = push_node(&mut tree, root_c, b"Zeta", 0, 11, 1);
        for i in 0..80 {
            let name = format!("z-{i:03}.txt");
            push_node(&mut tree, dir_z, name.as_bytes(), 10, 12, 0);
        }
        // Invalid out-of-bounds parent and a child hanging under it -> both yield path == "".
        let bad_parent = push_node(&mut tree, 999_999, b"orphan", 10, 13, 1);
        push_node(&mut tree, bad_parent, b"orphan_child.rs", 10, 14, 0);
        // Self-cycle and 2-node cycle with a descendant -> all yield path == "".
        let self_cycle = tree.nodes.len() as u32;
        push_node(&mut tree, self_cycle, b"self_loop.rs", 10, 15, 0);
        let cyc_a = tree.nodes.len() as u32;
        let cyc_b = cyc_a + 1;
        push_node(&mut tree, cyc_b, b"cyc_a", 0, 16, 1);
        push_node(&mut tree, cyc_a, b"cyc_b", 0, 17, 1);
        push_node(&mut tree, cyc_a, b"cyc_leaf.txt", 10, 18, 0);
        // Special child name under a pruned directory that escapes back to an earlier path.
        push_node(&mut tree, dir_z, b"A:\\hijack.rs", 10, 19, 0);
        // Invalid UTF-8 bytes and empty component name.
        push_node(&mut tree, dir_z, &[0xff, 0xfe, b'.', b'r', b's'], 10, 20, 0);
        push_node(&mut tree, dir_z, b"", 10, 21, 0);

        let config = FileSearchConfig::default();
        let empty_history = HashMap::new();
        let with_empty_path_history =
            HashMap::from([(String::new(), 4), (r"A:\hijack.rs".to_string(), 2)]);

        for history in [&empty_history, &with_empty_path_history] {
            for query in ["", "ext:rs", "file:", "folder:", "hijack", "!orphan"] {
                for limit in [3, 15, 100] {
                    assert_matches_reference(&tree, &config, query, limit, history);
                }
            }
        }
    }

    #[test]
    fn cancellable_fast_paths_respect_cancellation_across_query_kinds() {
        let mut tree = MftTree::default();
        let root = push_node(&mut tree, u32::MAX, b"C:\\", 0, 1, 1);
        let dir = push_node(&mut tree, root, b"work", 0, 2, 1);
        let total = CANCEL_CHECK_INTERVAL * 2 + 31;
        for i in 0..total {
            let name = if i.is_multiple_of(7) {
                format!("orbment-{i:05}.rs")
            } else {
                format!("file-{i:05}.txt")
            };
            push_node(&mut tree, dir, name.as_bytes(), i as u64, 10, 0);
        }
        let config = FileSearchConfig::default();
        let history = HashMap::from([(r"C:\work\orbment-00014.rs".to_string(), 2)]);
        for query in ["", "file:", "ext:rs", "orbment", r"C:\work ext:rs"] {
            let mut checks = 0usize;
            let interrupted =
                query_builtin_cancellable(&tree, &config, query, 50, &history, || {
                    checks += 1;
                    checks >= 2
                })
                .unwrap();
            assert!(interrupted.is_none(), "query={query:?} must stop on cancel");
            assert_eq!(checks, 2, "query={query:?}");
        }
    }
    #[test]
    fn disk_filters_match_reference_for_paths_ext_and_unicode() {
        let queries = [
            "",
            "ext:rs",
            "ext:ks",
            "!ext:rs",
            "report",
            "*orb*.rs",
            "size:>=100 file:",
            "folder:",
            r"C:\Docs ext:rs;txt !temp",
            r"\\server\share *报?.pdf",
            "οδυσσευς",
            "i\u{0307}ndex",
        ];
        let samples = [
            ("Report.RS", r"C:\Docs\Report.RS", 256u64, 10i64, false),
            ("Docs", r"C:\Docs", 0, 10, true),
            ("temp.rs", r"C:\Docs\temp.rs", 512, 10, false),
            (".RS", r"C:\Docs\.RS", 16, 10, false),
            ("temp.\u{212A}s", "C:\\Docs\\temp.\u{212A}s", 200, 10, false),
            ("ΟΔΥΣΣΕΥΣ.txt", r"C:\Docs\ΟΔΥΣΣΕΥΣ.txt", 64, 10, false),
            ("\u{0130}ndex.rs", r"C:\Docs\İndex.rs", 128, 10, false),
            (
                "年报告.PDF",
                r"\\?\UNC\Server\Share\年报告.PDF",
                1024,
                10,
                false,
            ),
            ("my-orb-file.rs", "C:/docs/my-orb-file.rs", 100, 10, false),
        ];

        for text in queries {
            let reference = Query::parse(text).unwrap();
            let mut query = DiskQuery::parse(text).unwrap();
            for &(name, path, size, modified, directory) in &samples {
                let expected = reference
                    .score(name, path, size, modified, directory)
                    .is_some();
                let actual = if query.is_empty() {
                    true
                } else {
                    query.matches_disk_without_path(name, size, modified, directory)
                        && (!query.needs_path() || query.matches_disk_path_terms(path))
                };
                assert_eq!(actual, expected, "query={text:?} path={path:?}");
            }
        }
    }

    #[test]
    fn swar_and_caseless_fast_matchers_cover_alignment_case_and_unicode_edges() {
        let mut lower = String::new();
        let mut chars = Vec::new();
        let eval = |term: &str, bytes: &[u8], lower: &mut String, chars: &mut Vec<char>| {
            let compiled = CompiledText::new(false, term.to_lowercase());
            let mut ready = false;
            compiled.eval_name(bytes, lower, &mut ready, chars)
        };

        // Sweep across 8-byte SWAR chunk boundaries for exact, prefix, substring, and miss.
        for pad in 0..=17 {
            let prefix = "x".repeat(pad);
            let sample = format!("{prefix}OrBmEnT_tail.rs");
            let expected = if pad == 0 { Some(500) } else { Some(100) };
            assert_eq!(
                eval("orbment", sample.as_bytes(), &mut lower, &mut chars),
                expected,
                "pad={pad}"
            );
            let cn_sample = format!("{prefix}项目报告_2026.docx");
            assert_eq!(
                eval("项目报告", cn_sample.as_bytes(), &mut lower, &mut chars),
                expected,
                "cn pad={pad}"
            );
            let miss = format!("{prefix}zzzzzzzz_none.dat");
            assert_eq!(
                eval("orbment", miss.as_bytes(), &mut lower, &mut chars),
                None
            );
            assert_eq!(
                eval("项目报告", miss.as_bytes(), &mut lower, &mut chars),
                None
            );
        }

        // Exact matches, single-byte matches, Kelvin 'K', Turkish 'İ', Greek sigma,
        // and invalid UTF-8.
        assert_eq!(
            eval("orbment", b"ORBMENT", &mut lower, &mut chars),
            Some(1000)
        );
        assert_eq!(
            eval("项目报告", "项目报告".as_bytes(), &mut lower, &mut chars),
            Some(1000)
        );
        assert_eq!(eval("z", b"Z", &mut lower, &mut chars), Some(1000));
        assert_eq!(eval("z", b"Zebra", &mut lower, &mut chars), Some(500));
        assert_eq!(eval("z", b"0123456789Z", &mut lower, &mut chars), Some(100));
        assert_eq!(
            eval("ks", "temp.\u{212A}s".as_bytes(), &mut lower, &mut chars),
            Some(100)
        );
        assert_eq!(
            eval(
                "i\u{0307}ndex",
                "\u{0130}ndex.rs".as_bytes(),
                &mut lower,
                &mut chars
            ),
            Some(500)
        );
        // A dot between cased letters is case-ignorable for Unicode final sigma.
        // The old search uses str::to_lowercase, which treats a space differently.
        assert_eq!(
            eval(
                "οδυσσευσ",
                "ΟΔΥΣΣΕΥΣ.txt".as_bytes(),
                &mut lower,
                &mut chars
            ),
            Some(500)
        );
        assert_eq!(
            eval(
                "οδυσσευς",
                "ΟΔΥΣΣΕΥΣ.txt".as_bytes(),
                &mut lower,
                &mut chars
            ),
            None
        );
        assert_eq!(
            eval(
                "οδυσσευς",
                "ΟΔΥΣΣΕΥΣ 1.txt".as_bytes(),
                &mut lower,
                &mut chars
            ),
            Some(500)
        );
        assert_eq!(
            eval(
                "orbment",
                &[0xff, 0xfe, b'o', b'r', b'b', b'm', b'e', b'n', b't'],
                &mut lower,
                &mut chars
            ),
            None
        );
        assert_eq!(
            eval(
                "报告",
                &[0xff, 0xfe, 0xe6, 0x8a, 0xa5, 0xe5, 0x91, 0x8a],
                &mut lower,
                &mut chars
            ),
            None
        );
    }

    #[test]
    fn parallel_scan_matches_reference_across_multibyte_wildcards_scopes_and_edges() {
        use crate::mft_engine::MftVolume;

        let mut tree = MftTree::default();
        let drives = [(r"E:\", b'E'), (r"C:\", b'C'), (r"D:\", b'D')];
        let per_drive_files = (PARALLEL_MIN_NODES / 3) + 600;

        for (drive_idx, (root_name, letter)) in drives.into_iter().enumerate() {
            let first = tree.nodes.len() as u32;
            let root = push_node(&mut tree, u32::MAX, root_name.as_bytes(), 0, 100, 1);
            let work = push_node(&mut tree, root, b"Work", 0, 110, 1);
            let excluded = push_node(&mut tree, root, b"Excluded", 0, 120, 1);
            let cn_dir = push_node(&mut tree, root, "中文资料".as_bytes(), 0, 130, 1);

            push_node(&mut tree, work, b"Orbment", 0, 140, 1);
            push_node(&mut tree, work, b"orbment-core.rs", 1024, 141, 0);
            push_node(&mut tree, work, b"my-Orbment-file.rs", 2048, 142, 0);
            // Duplicate path tie inside parallel chunk.
            push_node(&mut tree, work, b"my-Orbment-file.rs", 4096, 143, 0);
            push_node(&mut tree, excluded, b"orbment-hidden.rs", 512, 144, 0);
            push_node(&mut tree, excluded, b"A:\\escape-orbment.rs", 512, 145, 0);
            push_node(&mut tree, cn_dir, "年度报告.pdf".as_bytes(), 3000, 146, 0);
            push_node(&mut tree, cn_dir, "报告".as_bytes(), 0, 147, 1);
            push_node(
                &mut tree,
                cn_dir,
                "项目_Orbment_总结.md".as_bytes(),
                800,
                148,
                0,
            );
            push_node(&mut tree, cn_dir, "temp.\u{212A}s".as_bytes(), 64, 149, 0);
            push_node(&mut tree, cn_dir, "\u{0130}ndex.rs".as_bytes(), 64, 150, 0);
            push_node(&mut tree, cn_dir, "ΟΔΥΣΣΕΥΣ.txt".as_bytes(), 64, 151, 0);
            push_node(
                &mut tree,
                cn_dir,
                &[0xff, 0xfe, b'o', b'r', b'b', b'm', b'e', b'n', b't'],
                16,
                152,
                0,
            );

            for i in 0..per_drive_files {
                let name = if i.is_multiple_of(4099) {
                    format!("orbment_hit_{drive_idx}_{i:05}.rs")
                } else if i.is_multiple_of(5003) {
                    format!("中文文档_{drive_idx}_{i:05}.txt")
                } else if i.is_multiple_of(3) {
                    format!("普通文件_{drive_idx}_{i:05}.dat")
                } else {
                    format!("regular_asset_{drive_idx}_{i:05}.bin")
                };
                push_node(
                    &mut tree,
                    work,
                    name.as_bytes(),
                    i as u64,
                    200 + i as i64,
                    0,
                );
            }

            let count = tree.nodes.len() as u32 - first;
            tree.volumes.push(MftVolume {
                volume_serial: (drive_idx + 10) as u64,
                usn_journal_id: 0,
                last_usn: 0,
                root_frn: 5,
                first_node_index: first,
                node_count: count,
                drive_letter: u16::from(letter),
                flags: 0,
                reserved: 0,
            });
        }
        assert!(tree.nodes.len() > PARALLEL_MIN_NODES);

        let history = HashMap::from([
            (r"e:\work\my-orbment-file.rs".to_string(), 3),
            (r"D:\中文资料\年度报告.pdf".to_string(), 2),
        ]);
        let configs = [
            FileSearchConfig::default(),
            FileSearchConfig {
                included_drives: vec!["C:".into(), "D".into()],
                exclude_paths: vec![r"C:\Excluded".into(), r"D:\Excluded".into()],
                ..Default::default()
            },
        ];
        let queries = [
            "orbment",
            "orbment !hidden",
            "报告",
            "中文文档",
            "项目 orbment",
            "*报?.pdf",
            "*orb*.rs",
            "ext:rs",
            "ks",
            "i\u{0307}ndex",
            "οδυσσευς",
            r"D:\Work orbment",
            "definitely_no_match_keyword_99999",
            "绝对不存在的中文关键词",
        ];

        for config in &configs {
            for query in queries {
                for limit in [1, 17, 100] {
                    assert_matches_reference(&tree, config, query, limit, &history);
                }
            }
        }

        let name_rows = NameSearch::parse("报告", 10)
            .unwrap()
            .execute(&tree, &FileSearchConfig::default())
            .unwrap();
        let ref_rows = reference_query_builtin(
            &tree,
            &FileSearchConfig::default(),
            "报告",
            10,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(name_rows.len(), ref_rows.len());
        for (actual, expected) in name_rows.iter().zip(&ref_rows) {
            assert_eq!(actual.path, expected.path);
            assert_eq!(actual.name, expected.name);
        }
    }

    #[test]
    fn parallel_scan_honors_cancellation_without_scanning_full_tree() {
        let mut tree = MftTree::default();
        let root = push_node(&mut tree, u32::MAX, b"C:\\", 0, 1, 1);
        let dir = push_node(&mut tree, root, b"bulk", 0, 2, 1);
        let total = PARALLEL_MIN_NODES + CANCEL_CHECK_INTERVAL * 8;
        for i in 0..total {
            let name = format!("文档_{i:06}.txt");
            push_node(&mut tree, dir, name.as_bytes(), i as u64, 10, 0);
        }
        let config = FileSearchConfig::default();
        let history = HashMap::new();

        for query in ["orbment", "不存在的中文", "ext:rs", "*orb*.rs"] {
            let mut checks = 0usize;
            let interrupted =
                query_builtin_cancellable(&tree, &config, query, 100, &history, || {
                    checks += 1;
                    checks >= 2
                })
                .unwrap();
            assert!(interrupted.is_none(), "query={query:?} must cancel");
            assert_eq!(checks, 2, "query={query:?} should stop on second check");
        }
    }
}
