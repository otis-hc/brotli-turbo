//! Prefix codes for the encoder, and their descriptions (RFC 7932 §3).

use super::bitwriter::BitWriter;
use crate::tables::{CODE_LEN_ORDER, MAX_CODE_LEN, NUM_COMMAND_SYMS};

/// Sets `lens` and `codes` to a prefix code for `freqs` whose codewords
/// are at most `max_len` bits, bit-reversed for LSB-first output. With
/// fewer than two used symbols every length is 0: a code of one symbol
/// takes no bits.
pub(super) fn build_code(freqs: &[u32], max_len: usize, lens: &mut [u8], codes: &mut [u16]) {
    build_lengths(freqs, max_len, lens);
    canonical_codes(lens, codes);
}

/// Lengths from Moffat and Katajainen's in-place minimum-redundancy
/// algorithm ("In-Place Calculation of Minimum-Redundancy Codes", 1995); if
/// any exceed `max_len`, they are shortened as miniz does, then handed out
/// again by frequency.
#[allow(clippy::cast_possible_truncation)] // symbols < 2^10, lengths <= 15
fn build_lengths(freqs: &[u32], max_len: usize, lens: &mut [u8]) {
    lens.fill(0);

    // (frequency, symbol) in one key, sorted by frequency.
    let mut keys = [0u64; NUM_COMMAND_SYMS];
    let mut n = 0;
    for (sym, &freq) in freqs.iter().enumerate() {
        if freq != 0 {
            keys[n] = (u64::from(freq) << 16) | sym as u64;
            n += 1;
        }
    }
    if n < 2 {
        return;
    }
    let keys = &mut keys[..n];
    keys.sort_unstable();

    let mut a = [0u32; NUM_COMMAND_SYMS];
    let a = &mut a[..n];
    for (slot, key) in a.iter_mut().zip(keys.iter()) {
        *slot = (key >> 16) as u32;
    }
    minimum_redundancy(a);

    // `a` now holds lengths, non-increasing as frequency rises.
    let mut count = [0u32; MAX_CODE_LEN + 1];
    for &len in a.iter() {
        count[(len as usize).min(max_len)] += 1;
    }
    let mut kraft: u32 = (1..=max_len).map(|len| count[len] << (max_len - len)).sum();
    while kraft > 1 << max_len {
        count[max_len] -= 1;
        if let Some(len) = (1..max_len).rev().find(|&len| count[len] != 0) {
            count[len] -= 1;
            count[len + 1] += 2;
        }
        kraft -= 1;
    }

    // Longest codewords go to the rarest symbols.
    let mut keys = keys.iter();
    for len in (1..=max_len).rev() {
        for key in keys.by_ref().take(count[len] as usize) {
            lens[(key & 0xFFFF) as usize] = len as u8;
        }
    }
}

/// Moffat–Katajainen: turns frequencies sorted ascending into codeword
/// lengths, in place, in linear time.
#[allow(clippy::cast_possible_truncation)] // indices < 2^10
fn minimum_redundancy(a: &mut [u32]) {
    let n = a.len();
    // Phase 1: build the tree, leaving parent pointers in `a`.
    a[0] += a[1];
    let (mut root, mut leaf) = (0, 2);
    for next in 1..n - 1 {
        if leaf >= n || a[root] < a[leaf] {
            a[next] = a[root];
            a[root] = next as u32;
            root += 1;
        } else {
            a[next] = a[leaf];
            leaf += 1;
        }
        if leaf >= n || (root < next && a[root] < a[leaf]) {
            a[next] += a[root];
            a[root] = next as u32;
            root += 1;
        } else {
            a[next] += a[leaf];
            leaf += 1;
        }
    }
    // Phase 2: internal node depths.
    a[n - 2] = 0;
    for next in (0..n - 2).rev() {
        a[next] = a[a[next] as usize] + 1;
    }
    // Phase 3: leaf depths. `root` and `next` are one past the slot they name.
    let (mut avail, mut used, mut depth) = (1u32, 0u32, 0u32);
    let (mut root, mut next) = (n - 1, n);
    while avail > 0 {
        while root > 0 && a[root - 1] == depth {
            used += 1;
            root -= 1;
        }
        while avail > used {
            a[next - 1] = depth;
            next -= 1;
            avail -= 1;
        }
        avail = 2 * used;
        depth += 1;
        used = 0;
    }
}

/// Canonical codewords for `lens`, bit-reversed for LSB-first output.
#[allow(clippy::cast_possible_truncation)] // codewords are at most 15 bits
fn canonical_codes(lens: &[u8], codes: &mut [u16]) {
    let mut count = [0u16; MAX_CODE_LEN + 1];
    for &len in lens {
        count[usize::from(len)] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; MAX_CODE_LEN + 1];
    for len in 1..=MAX_CODE_LEN {
        next[len] = (next[len - 1] + count[len - 1]) << 1;
    }
    for (code, &len) in codes.iter_mut().zip(lens) {
        *code = 0;
        if len != 0 {
            let len = usize::from(len);
            *code = (u32::from(next[len]).reverse_bits() >> (32 - len)) as u16;
            next[len] += 1;
        }
    }
}

/// Writes the description of the code with `lens` over the alphabet
/// `lens` spans. A code of one symbol is described by `freqs`' first used
/// symbol.
#[allow(clippy::cast_possible_truncation)] // < 2^10
pub(super) fn write_code(w: &mut BitWriter, freqs: &[u32], lens: &[u8]) {
    let width = usize::BITS - (lens.len() - 1).leading_zeros();
    let mut symbols = [0usize; 4];
    let mut count = 0;
    for (symbol, _) in lens.iter().enumerate().filter(|&(_, &len)| len != 0) {
        if count < 4 {
            symbols[count] = symbol;
        }
        count += 1;
    }
    if count > 4 {
        write_complex(w, lens);
        return;
    }
    if count == 0 {
        symbols[0] = freqs.iter().position(|&f| f != 0).unwrap_or(0);
        count = 1;
    }
    // A simple code: its lengths follow from the symbols' order.
    let symbols = &mut symbols[..count];
    symbols.sort_by_key(|&s| lens[s]);
    w.write(1, 2);
    w.write(count as u64 - 1, 2);
    for &symbol in &*symbols {
        w.write(symbol as u64, width);
    }
    if count == 4 {
        w.write(u64::from(lens[symbols[0]] == 1), 1);
    }
}

/// Codeword and length of each code length code length, 0 to 5.
const CODE_LEN_LEN: [(u64, u32); 6] = [(0, 2), (7, 4), (3, 3), (2, 2), (1, 2), (15, 4)];

/// Writes a complex prefix code: its lengths, run-length coded and then
/// prefix coded themselves (§3.5).
#[allow(clippy::cast_possible_truncation)] // symbols < 18
fn write_complex(w: &mut BitWriter, lens: &[u8]) {
    let end = lens.iter().rposition(|&l| l != 0).map_or(0, |i| i + 1);
    let mut tokens = [(0u8, 0u8); NUM_COMMAND_SYMS];
    let count = run_lengths(&lens[..end], &mut tokens);
    let tokens = &tokens[..count];

    let mut freqs = [0u32; 18];
    for &(symbol, _) in tokens {
        freqs[usize::from(symbol)] += 1;
    }
    let (mut code_lens, mut codes) = ([0u8; 18], [0u16; 18]);
    build_code(&freqs, 5, &mut code_lens, &mut codes);
    // One code length symbol: it takes no bits, and every length is sent.
    let single = !code_lens.iter().any(|&l| l != 0);
    let mut sent = code_lens;
    if single {
        sent[usize::from(tokens[0].0)] = 1;
    }

    let hskip = match (sent[1], sent[2], sent[3]) {
        (0, 0, 0) => 3,
        (0, 0, _) => 2,
        _ => 0,
    };
    let last = if single {
        CODE_LEN_ORDER.len() - 1
    } else {
        CODE_LEN_ORDER
            .iter()
            .rposition(|&s| sent[s] != 0)
            .unwrap_or(0)
    };
    w.write(hskip as u64, 2);
    for &symbol in &CODE_LEN_ORDER[hskip..=last] {
        let (bits, n) = CODE_LEN_LEN[usize::from(sent[symbol])];
        w.write(bits, n);
    }
    for &(symbol, extra) in tokens {
        let s = usize::from(symbol);
        w.write(codes[s].into(), code_lens[s].into());
        match symbol {
            16 => w.write(extra.into(), 2),
            17 => w.write(extra.into(), 3),
            _ => {}
        }
    }
}

/// Run-length codes `lens` into code length symbols and their extra bits.
/// Returns how many there are.
fn run_lengths(lens: &[u8], tokens: &mut [(u8, u8)]) -> usize {
    let mut n = 0;
    let mut push = |token| {
        tokens[n] = token;
        n += 1;
    };
    let mut previous = 8;
    let mut i = 0;
    while i < lens.len() {
        let value = lens[i];
        let run = lens[i..].iter().take_while(|&&l| l == value).count();
        i += run;
        let mut reps = run;
        if value == 0 {
            if reps == 11 {
                push((0, 0));
                reps -= 1;
            }
            repeat(&mut push, 0, 17, 3, reps);
        } else {
            if value != previous {
                push((value, 0));
                reps -= 1;
            }
            if reps == 7 {
                push((value, 0));
                reps -= 1;
            }
            repeat(&mut push, value, 16, 2, reps);
            previous = value;
        }
    }
    n
}

/// Pushes `reps` repeats of `value`: one by one if fewer than 3, else as
/// a run of `code`s, each with `bits` extra bits, most significant first.
#[allow(clippy::cast_possible_truncation)] // extra bits < 8
fn repeat(push: &mut impl FnMut((u8, u8)), value: u8, code: u8, bits: u32, reps: usize) {
    if reps < 3 {
        for _ in 0..reps {
            push((value, 0));
        }
        return;
    }
    let mut digits = [0u8; 8];
    let mut count = 0;
    let mut r = reps - 3;
    loop {
        digits[count] = (r & ((1 << bits) - 1)) as u8;
        count += 1;
        r >>= bits;
        if r == 0 {
            break;
        }
        r -= 1;
    }
    for &digit in digits[..count].iter().rev() {
        push((code, digit));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngExt;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn lengths_form_complete_limited_codes() {
        let mut rng = rand::rng();
        for _ in 0..500 {
            let (syms, max_len) = if rng.random_bool(0.5) {
                (18, 5)
            } else {
                (rng.random_range(2..=NUM_COMMAND_SYMS), 15)
            };
            // Exponential frequencies force lengths past the limit.
            let freqs: Vec<u32> = (0..syms)
                .map(|_| {
                    if rng.random_bool(0.2) {
                        0
                    } else {
                        1 << rng.random_range(0..24)
                    }
                })
                .collect();
            let mut lens = vec![0u8; syms];
            build_lengths(&freqs, max_len, &mut lens);
            if freqs.iter().filter(|&&f| f != 0).count() < 2 {
                assert!(lens.iter().all(|&l| l == 0));
                continue;
            }
            let kraft: u64 = lens
                .iter()
                .filter(|&&l| l != 0)
                .map(|&l| 1u64 << (15 - l))
                .sum();
            assert_eq!(kraft, 1 << 15, "incomplete or oversubscribed: {lens:?}");
            assert!(lens.iter().all(|&l| usize::from(l) <= max_len));
            for (sym, &freq) in freqs.iter().enumerate() {
                assert!(
                    freq == 0 || lens[sym] != 0,
                    "used symbol {sym} has no codeword"
                );
            }
        }
    }

    /// Expands repeat codes as a decoder does (§3.5).
    fn expand(tokens: &[(u8, u8)]) -> Vec<u8> {
        let (mut out, mut prev, mut repeat, mut repeat_len) = (Vec::new(), 8, 0usize, 0);
        for &(symbol, extra) in tokens {
            if symbol < 16 {
                out.push(symbol);
                repeat = 0;
                if symbol != 0 {
                    prev = symbol;
                }
                continue;
            }
            let (bits, len) = if symbol == 16 { (2, prev) } else { (3, 0) };
            if repeat_len != len {
                repeat = 0;
                repeat_len = len;
            }
            let old = repeat;
            if repeat > 0 {
                repeat = (repeat - 2) << bits;
            }
            repeat += usize::from(extra) + 3;
            out.extend(core::iter::repeat_n(len, repeat - old));
        }
        out
    }

    #[test]
    fn run_lengths_expand_back() {
        let mut rng = rand::rng();
        for _ in 0..2000 {
            let mut lens = Vec::new();
            while lens.len() < NUM_COMMAND_SYMS - 100 {
                let value = if rng.random_bool(0.4) {
                    0
                } else {
                    rng.random_range(1..=15)
                };
                let run = rng.random_range(1..=100);
                lens.extend(core::iter::repeat_n(value, run));
            }
            let mut tokens = [(0, 0); NUM_COMMAND_SYMS];
            let n = run_lengths(&lens, &mut tokens);
            assert_eq!(expand(&tokens[..n]), lens);
        }
    }
}
