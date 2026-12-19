//! Prefix codes (RFC 7932 §3): reading their descriptions and decoding
//! with lookup tables.
//!
//! Each code has a root table of [`ROOT_SIZE`] entries, indexed by the next
//! [`ROOT_BITS`] bits. An entry holds a symbol in its high 24 bits and its
//! codeword length in the low 8. Codewords longer than [`ROOT_BITS`] go
//! through a link entry instead, whose length is past [`ROOT_BITS`] by the
//! index bits of a second-level table, and whose high bits are where that
//! table starts in [`Tables::sub`].

use alloc::vec::Vec;

use super::bitreader::{BitReader, mask};
use crate::Error;
use crate::tables::{CODE_LEN_ORDER, MAX_CODE_LEN, NUM_COMMAND_SYMS};

pub(super) const ROOT_BITS: u32 = 10;
const ROOT_SIZE: usize = 1 << ROOT_BITS;

/// A code's root table.
pub(super) type Root = [u32; ROOT_SIZE];

/// The decode tables of a meta-block's codes.
#[derive(Default)]
pub(super) struct Tables {
    pub(super) roots: Vec<Root>,
    /// The second-level tables of every code.
    pub(super) sub: Vec<u32>,
}

impl Tables {
    pub(super) fn clear(&mut self) {
        self.roots.clear();
        self.sub.clear();
    }

    /// Decodes a symbol of code `code`. At least 15 bits must be buffered.
    #[inline]
    pub(super) fn decode(&self, code: usize, br: &mut BitReader<'_>) -> usize {
        decode(&self.roots[code], &self.sub, br)
    }
}

/// Decodes a symbol with `root` and the second-level tables `sub`. At least
/// 15 bits must be buffered.
#[inline]
pub(super) const fn decode(root: &Root, sub: &[u32], br: &mut BitReader<'_>) -> usize {
    let bits = br.peek();
    #[allow(clippy::cast_possible_truncation)] // masked
    let mut entry = root[bits as usize & (ROOT_SIZE - 1)];
    let len = entry & 0xFF;
    if len > ROOT_BITS {
        #[allow(clippy::cast_possible_truncation)] // masked
        let index = (bits >> ROOT_BITS & mask(len - ROOT_BITS)) as usize;
        br.consume(ROOT_BITS);
        entry = sub[(entry >> 8) as usize + index];
    }
    br.consume(entry & 0xFF);
    (entry >> 8) as usize
}

/// Reads a prefix code over `alphabet` symbols and adds its tables to
/// `tables`. Returns its index in [`Tables::roots`].
pub(super) fn read_code(
    br: &mut BitReader<'_>,
    alphabet: usize,
    tables: &mut Tables,
) -> Result<usize, Error> {
    read_code_as(br, alphabet, tables, None)
}

/// Reads a prefix code as [`read_code`] does, whose table entries decode to
/// `values[symbol]` instead of the symbol if there are `values`: below
/// 2^24.
pub(super) fn read_code_as(
    br: &mut BitReader<'_>,
    alphabet: usize,
    tables: &mut Tables,
    values: Option<&[u32]>,
) -> Result<usize, Error> {
    let value = |symbol: u32| values.map_or(symbol, |v| v[symbol as usize]);
    let mut lens = [0u8; NUM_COMMAND_SYMS];
    let lens = &mut lens[..alphabet];
    br.refill();
    let hskip = br.bits(2);
    if hskip == 1 {
        if let Some(symbol) = read_simple(br, lens)? {
            tables.roots.push([value(symbol) << 8; ROOT_SIZE]);
            return Ok(tables.roots.len() - 1);
        }
    } else {
        read_complex(br, hskip as usize, lens)?;
    }
    Ok(build(tables, lens, value))
}

/// Reads a simple prefix code's lengths into `lens`, or returns its one
/// symbol, which takes no bits.
fn read_simple(br: &mut BitReader<'_>, lens: &mut [u8]) -> Result<Option<u32>, Error> {
    let count = br.bits(2) as usize + 1;
    let width = usize::BITS - (lens.len() - 1).leading_zeros();
    let mut symbols = [0; 4];
    for i in 0..count {
        br.refill();
        let symbol = br.bits(width);
        if symbol as usize >= lens.len() || symbols[..i].contains(&symbol) {
            return Err(Error::InvalidPrefixCode);
        }
        symbols[i] = symbol;
    }
    let order: &[u8] = match count {
        1 => return Ok(Some(symbols[0])),
        2 => &[1, 1],
        3 => &[1, 2, 2],
        _ if br.bits(1) == 0 => &[2, 2, 2, 2],
        _ => &[1, 2, 3, 3],
    };
    for (&symbol, &len) in symbols.iter().zip(order) {
        lens[symbol as usize] = len;
    }
    Ok(None)
}

/// The code length code's own lengths are sent in a fixed code: an index
/// of 4 bits gives the length and the bits it takes.
const CODE_LEN_LEN: [(u8, u8); 16] = [
    (0, 2),
    (4, 2),
    (3, 2),
    (2, 3),
    (0, 2),
    (4, 2),
    (3, 2),
    (1, 4),
    (0, 2),
    (4, 2),
    (3, 2),
    (2, 3),
    (0, 2),
    (4, 2),
    (3, 2),
    (5, 4),
];

/// Reads a complex prefix code's lengths into `lens` (§3.5).
#[allow(clippy::cast_possible_truncation)] // lengths <= 15, symbols < 18
fn read_complex(br: &mut BitReader<'_>, hskip: usize, lens: &mut [u8]) -> Result<(), Error> {
    let mut code_lens = [0u8; 18];
    let mut space = 32i32;
    let mut used = 0;
    br.refill();
    for &symbol in &CODE_LEN_ORDER[hskip..] {
        let (len, bits) = CODE_LEN_LEN[(br.peek() & 0xF) as usize];
        br.consume(u32::from(bits));
        code_lens[symbol] = len;
        if len != 0 {
            space -= 32 >> len;
            used += 1;
            if space <= 0 {
                break;
            }
        }
        br.refill();
    }
    if space != 0 && used != 1 {
        return Err(Error::InvalidPrefixCode);
    }

    // The code length code, at most 5 bits: one table level.
    let mut table = [(0u8, 0u8); 32];
    let mut code = 0u32;
    for len in 1..=5 {
        for (symbol, _) in code_lens.iter().enumerate().filter(|&(_, &l)| l == len) {
            let reversed = (code.reverse_bits() >> (32 - len)) as usize;
            for slot in table.iter_mut().skip(reversed).step_by(1 << len) {
                *slot = (symbol as u8, len);
            }
            code += 1;
        }
        code <<= 1;
    }
    if used == 1 {
        let symbol = code_lens.iter().position(|&l| l != 0).unwrap_or(0);
        table = [(symbol as u8, 0); 32];
    }

    let mut prev = 8;
    let (mut repeat, mut repeat_len) = (0usize, 0u8);
    let mut space = 32768i32;
    let mut i = 0;
    while i < lens.len() && space > 0 {
        br.refill();
        let (symbol, bits) = table[(br.peek() & 0x1F) as usize];
        br.consume(u32::from(bits));
        if symbol < 16 {
            repeat = 0;
            lens[i] = symbol;
            if symbol != 0 {
                prev = symbol;
                space -= 32768 >> symbol;
            }
            i += 1;
            continue;
        }
        let (extra, len) = if symbol == 16 { (2, prev) } else { (3, 0) };
        if repeat_len != len {
            repeat = 0;
            repeat_len = len;
        }
        let old = repeat;
        if repeat > 0 {
            repeat = (repeat - 2) << extra;
        }
        repeat += br.bits(extra) as usize + 3;
        let delta = repeat - old;
        if i + delta > lens.len() {
            return Err(Error::InvalidPrefixCode);
        }
        lens[i..i + delta].fill(len);
        i += delta;
        if len != 0 {
            #[allow(clippy::cast_possible_wrap)] // delta <= lens.len()
            let delta = delta as i32;
            space -= delta << (15 - len);
        }
    }
    if space != 0 {
        return Err(Error::InvalidPrefixCode);
    }
    Ok(())
}

/// Adds the tables of the complete code with lengths `lens` to `tables`,
/// its symbols decoding to `value(symbol)`. Returns its index in
/// [`Tables::roots`].
#[allow(clippy::cast_possible_truncation)] // symbols and offsets < 2^24
fn build(tables: &mut Tables, lens: &[u8], value: impl Fn(u32) -> u32) -> usize {
    let mut count = [0u16; MAX_CODE_LEN + 1];
    for &len in lens {
        count[usize::from(len)] += 1;
    }
    count[0] = 0;
    let max_len = (1..=MAX_CODE_LEN)
        .rev()
        .find(|&l| count[l] != 0)
        .unwrap_or(0);

    // Symbols sorted by codeword length, then by value: canonical order.
    let mut offsets = [0u16; MAX_CODE_LEN + 2];
    for len in 1..=MAX_CODE_LEN {
        offsets[len + 1] = offsets[len] + count[len];
    }
    let mut sorted = [0u16; NUM_COMMAND_SYMS];
    for (symbol, &len) in lens.iter().enumerate() {
        if len != 0 {
            let slot = &mut offsets[usize::from(len)];
            sorted[usize::from(*slot)] = symbol as u16;
            *slot += 1;
        }
    }

    let mut root = [0; ROOT_SIZE];
    let sub = &mut tables.sub;
    let mut remaining = count;
    let mut sorted = sorted.iter();
    let mut code = 0u32;
    let mut sub_prefix = usize::MAX;
    let (mut sub_start, mut sub_bits) = (0, 0);
    for len in 1..=max_len {
        for _ in 0..count[len] {
            let symbol = value(sorted.next().copied().unwrap_or_default().into()) << 8;
            // The stream is read LSB first: the index is the reversed codeword.
            let reversed = (code.reverse_bits() >> (32 - len)) as usize;
            if len <= ROOT_BITS as usize {
                replicate(&mut root, reversed, len, symbol);
            } else {
                let prefix = reversed & (ROOT_SIZE - 1);
                if prefix != sub_prefix {
                    sub_prefix = prefix;
                    sub_bits = subtable_bits(&remaining, len, max_len);
                    sub_start = sub.len();
                    sub.resize(sub_start + (1 << sub_bits), 0);
                    root[prefix] = (sub_start << 8 | (ROOT_BITS as usize + sub_bits)) as u32;
                }
                replicate(
                    &mut sub[sub_start..sub_start + (1 << sub_bits)],
                    reversed >> ROOT_BITS,
                    len - ROOT_BITS as usize,
                    symbol,
                );
            }
            remaining[len] -= 1;
            code += 1;
        }
        code <<= 1;
    }
    tables.roots.push(root);
    tables.roots.len() - 1
}

/// Writes the entry for a `len`-bit codeword at `first` and every index
/// that shares its low `len` bits.
#[allow(clippy::cast_possible_truncation)] // len <= 15
fn replicate(table: &mut [u32], first: usize, len: usize, symbol: u32) {
    for slot in table.iter_mut().skip(first).step_by(1 << len) {
        *slot = symbol | len as u32;
    }
}

/// Index bits of a subtable whose first codeword is `len` bits: enough to
/// hold every remaining codeword under its prefix.
fn subtable_bits(remaining: &[u16], len: usize, max_len: usize) -> usize {
    let root = ROOT_BITS as usize;
    let mut bits = len - root;
    let mut space = 1i32 << bits;
    while root + bits < max_len {
        space -= i32::from(remaining[root + bits]);
        if space <= 0 {
            break;
        }
        bits += 1;
        space <<= 1;
    }
    bits
}
