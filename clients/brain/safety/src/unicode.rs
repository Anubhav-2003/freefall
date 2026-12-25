//! `unicodedata` and `str.casefold` as the gate's Python reads them: NFKC,
//! NFD, NFC, case folding and the few categories the rules need. The tables
//! are generated from Python (`clients/scripts/safety_fixture.py`).

use crate::unicode_tables::{ALPHA, CASEFOLD, CCC, COMPOSE, MN, NFD, NFKD};

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const S_COUNT: u32 = L_COUNT * V_COUNT * T_COUNT;

fn find<T: Copy>(ranges: &[(u32, u32, T)], c: char) -> Option<T> {
    let cp = c as u32;
    let i = ranges.partition_point(|r| r.1 < cp);
    ranges.get(i).filter(|r| cp >= r.0).map(|r| r.2)
}

fn lookup(table: &'static [(u32, &'static str)], c: char) -> Option<&'static str> {
    table
        .binary_search_by_key(&(c as u32), |e| e.0)
        .ok()
        .map(|i| table[i].1)
}

fn ccc(c: char) -> u8 {
    find(CCC, c).unwrap_or(0)
}

/// Category Mn.
pub fn is_mn(c: char) -> bool {
    find(MN, c).is_some()
}

/// `c.isalpha()`, with the script of the character's Unicode name: 0 for a
/// script the word lists do not cover, else an index into `SCRIPTS`.
pub fn alpha_script(c: char) -> Option<u8> {
    find(ALPHA, c)
}

fn decompose(c: char, table: &'static [(u32, &'static str)], out: &mut Vec<char>) {
    let s = (c as u32).wrapping_sub(S_BASE);
    if s < S_COUNT {
        let jamo = |cp| char::from_u32(cp).unwrap_or(c);
        out.push(jamo(L_BASE + s / (V_COUNT * T_COUNT)));
        out.push(jamo(V_BASE + s % (V_COUNT * T_COUNT) / T_COUNT));
        if s % T_COUNT != 0 {
            out.push(jamo(T_BASE + s % T_COUNT));
        }
    } else if let Some(d) = lookup(table, c) {
        out.extend(d.chars());
    } else {
        out.push(c);
    }
}

/// Decomposed and in canonical order.
fn decomposed(text: &str, table: &'static [(u32, &'static str)]) -> Vec<char> {
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        decompose(c, table, &mut out);
    }
    let mut i = 0;
    while i < out.len() {
        if ccc(out[i]) == 0 {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < out.len() && ccc(out[j]) != 0 {
            j += 1;
        }
        out[i..j].sort_by_key(|&c| ccc(c));
        i = j;
    }
    out
}

fn compose_pair(a: char, b: char) -> Option<char> {
    let (a, b) = (a as u32, b as u32);
    let l = a.wrapping_sub(L_BASE);
    let v = b.wrapping_sub(V_BASE);
    if l < L_COUNT && v < V_COUNT {
        return char::from_u32(S_BASE + (l * V_COUNT + v) * T_COUNT);
    }
    let s = a.wrapping_sub(S_BASE);
    let t = b.wrapping_sub(T_BASE);
    if s < S_COUNT && s % T_COUNT == 0 && t > 0 && t < T_COUNT {
        return char::from_u32(a + t);
    }
    let i = COMPOSE.binary_search_by_key(&(a, b), |e| (e.0, e.1)).ok()?;
    char::from_u32(COMPOSE[i].2)
}

fn compose(chars: Vec<char>) -> String {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut starter: Option<usize> = None;
    let mut last = 0u8;
    for c in chars {
        let cc = ccc(c);
        if let Some(s) = starter
            && (out.len() == s + 1 || (cc != 0 && last < cc))
            && let Some(joined) = compose_pair(out[s], c)
        {
            out[s] = joined;
            continue;
        }
        if cc == 0 {
            starter = Some(out.len());
        }
        last = cc;
        out.push(c);
    }
    out.into_iter().collect()
}

pub fn nfkc(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    compose(decomposed(text, NFKD))
}

pub fn nfd(text: &str) -> String {
    decomposed(text, NFD).into_iter().collect()
}

pub fn nfc(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    compose(decomposed(text, NFD))
}

pub fn casefold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match lookup(CASEFOLD, c) {
            Some(f) => out.push_str(f),
            None => out.push(c),
        }
    }
    out
}
