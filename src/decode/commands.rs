//! A compressed meta-block's commands (RFC 7932 §9.3, §10).
//!
//! Decoding goes a step at a time: a command's insert-and-copy lengths, its
//! literals, then its distance and copy. While the input has room for a
//! whole step, steps run unchecked; near its end each runs on a copy of the
//! state, and one that reads past the end is undone, so a stream decoder
//! can wait for more input and run it again.

use super::bitreader::BitReader;
use super::header::{Block, COMMAND, DISTANCE, LITERAL, MetaBlock};
use super::huffman::{Root, decode};
use crate::Error;
use crate::dictionary::{MAX_TRANSFORMED_LEN, NDBITS, NUM_TRANSFORMS, transformed_word};
use crate::tables::{
    CELL_COPY, CELL_INSERT, CONTEXT_LUT, COPY_BASE, INITIAL_DISTANCES, INSERT_BASE, MAX_WORD_LEN,
    MIN_WORD_LEN, NUM_COMMAND_SYMS, SHORT_DIST_DELTA, SHORT_DIST_INDEX,
};

/// How far past a copy the fast copies may write.
pub(super) const WILD: usize = 16;

/// `dist_ctx` of a command that reuses the last distance.
const IMPLICIT: u8 = 4;

#[derive(Clone, Copy)]
struct CommandCode {
    insert_base: u32,
    copy_base: u32,
    /// The distance context, from the copy length, or [`IMPLICIT`].
    dist_ctx: u8,
}

#[allow(clippy::cast_possible_truncation)] // < 704
/// Padded to a power of two, so a masked symbol indexes it unchecked.
static COMMANDS: [CommandCode; 1024] = {
    let mut codes = [CommandCode {
        insert_base: 0,
        copy_base: 0,
        dist_ctx: 0,
    }; 1024];
    let mut code = 0;
    while code < NUM_COMMAND_SYMS {
        let cell = code >> 6;
        let insert = CELL_INSERT[cell] as usize + ((code >> 3) & 7);
        let copy = CELL_COPY[cell] as usize + (code & 7);
        codes[code] = CommandCode {
            insert_base: INSERT_BASE[insert],
            copy_base: COPY_BASE[copy],
            dist_ctx: if cell < 2 {
                IMPLICIT
            } else if copy < 3 {
                copy as u8
            } else {
                3
            },
        };
        code += 1;
    }
    codes
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Command,
    Literals,
    Distance,
}

/// What decoding carries from command to command, and the last distances
/// from meta-block to meta-block.
#[derive(Clone, Copy)]
pub(super) struct State {
    pub(super) blocks: [Block; 3],
    dists: [u32; 4],
    phase: Phase,
    insert: u32,
    copy: u32,
    dist_ctx: u8,
}

impl State {
    pub(super) const fn new() -> Self {
        Self {
            blocks: [Block::ENDLESS; 3],
            dists: INITIAL_DISTANCES,
            phase: Phase::Command,
            insert: 0,
            copy: 0,
            dist_ctx: 0,
        }
    }

    /// Saves a command stopped in its literals or before its distance.
    const fn suspend(&mut self, insert: u32, copy: u32, dist_ctx: u8) {
        (self.insert, self.copy, self.dist_ctx) = (insert, copy, dist_ctx);
        self.phase = if insert > 0 {
            Phase::Literals
        } else {
            Phase::Distance
        };
    }
}

/// Where a meta-block's output goes.
pub(super) struct Output<'a> {
    pub(super) dst: &'a mut [u8],
    pub(super) pos: usize,
    /// Where the meta-block ends.
    pub(super) end: usize,
    /// The stream's output before `dst[0]`, which distances still count.
    pub(super) before: usize,
    pub(super) window: usize,
    /// Where to stop, between commands, to hand output out.
    pub(super) pause: usize,
}

/// Why decoding a meta-block stopped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Stop {
    Done,
    NeedInput,
    Pause,
}

// `#[inline]` alone decodes 15-27% slower on Silesia.
#[allow(clippy::inline_always)]
impl MetaBlock {
    /// Decodes commands until the meta-block ends, the input runs out or
    /// the output reaches `out.pause`.
    pub(super) fn run(
        &self,
        st: &mut State,
        br: &mut BitReader<'_>,
        out: &mut Output<'_>,
    ) -> Result<Stop, Error> {
        loop {
            if br.has_margin() {
                // Locals, so they stay in registers.
                let (mut local_br, mut local_st) = (br.clone(), *st);
                let stop = self.fast(&mut local_st, &mut local_br, out);
                (*br, *st) = (local_br, local_st);
                if let Some(stop) = stop? {
                    return Ok(stop);
                }
            }
            let saved = (br.clone(), *st, out.pos);
            let result = self.step(st, br, out, true);
            if br.overflowed() {
                (*br, *st, out.pos) = saved;
                return Ok(Stop::NeedInput);
            }
            if let Some(stop) = result? {
                return Ok(stop);
            }
        }
    }

    /// Runs whole commands while the input's margin lasts, after finishing
    /// one a checked step left.
    fn fast(
        &self,
        st: &mut State,
        br: &mut BitReader<'_>,
        out: &mut Output<'_>,
    ) -> Result<Option<Stop>, Error> {
        if st.phase != Phase::Command {
            if let Some(stop) = self.step(st, br, out, false)? {
                return Ok(Some(stop));
            }
            if st.phase != Phase::Command {
                return self.step(st, br, out, false);
            }
        }
        self.fast_commands(st, br, out)
    }

    /// The loop of [`fast`](Self::fast), on its own so its state has the
    /// registers to itself.
    #[inline(never)]
    fn fast_commands(
        &self,
        st: &mut State,
        reader: &mut BitReader<'_>,
        out: &mut Output<'_>,
    ) -> Result<Option<Stop>, Error> {
        // A local, so it stays in registers.
        let mut local = reader.clone();
        let br = &mut local;
        let sub = &self.tables.sub[..];
        let [mut lit_block, mut cmd_block, mut dist_block] = st.blocks;
        let mut cmd_root = self.root(&self.command_trees, cmd_block.kind as usize);
        let mut literals = self.literal_codes(lit_block.kind as usize);
        let mut dist_roots = self.distance_roots(dist_block.kind as usize);
        let [mut d0, mut d1, mut d2, mut d3] = st.dists;
        let (end, pause, window, before) = (out.end, out.pause, out.window, out.before);
        let buf = &mut *out.dst;
        let mut pos = out.pos;
        let result = loop {
            if !br.has_margin() {
                break Ok(None);
            }
            if pos >= pause {
                break Ok(Some(Stop::Pause));
            }
            if cmd_block.left == 0 {
                *br = self.switch(COMMAND, &mut cmd_block, br.clone());
                cmd_root = self.root(&self.command_trees, cmd_block.kind as usize);
            }
            cmd_block.left -= 1;
            br.refill();
            #[allow(clippy::cast_possible_truncation)] // < 2^20
            let value = decode(cmd_root, sub, br) as u32;
            let code = COMMANDS[value as usize & (COMMANDS.len() - 1)];
            let (insert_extra, copy_extra) = (value >> 10 & 31, value >> 15);
            // 41 bits are left of the refill: enough unless both lengths
            // are long.
            if insert_extra + copy_extra > 41 {
                br.refill();
            }
            let mut insert = code.insert_base + br.bits(insert_extra);
            let copy = code.copy_base + br.bits(copy_extra);
            if insert as usize > end - pos {
                break Err(Error::InvalidData);
            }
            while insert > 0 {
                if lit_block.left == 0 {
                    *br = self.switch(LITERAL, &mut lit_block, br.clone());
                    literals = self.literal_codes(lit_block.kind as usize);
                }
                let n = insert.min(lit_block.left) as usize;
                let done = literals.decode(&mut buf[..pos + n], pos, sub, br);
                pos += done;
                #[allow(clippy::cast_possible_truncation)] // <= n
                let done = done as u32;
                insert -= done;
                lit_block.left -= done;
                if done as usize != n {
                    break;
                }
            }
            if insert > 0 || (pos != end && !br.has_margin()) {
                st.suspend(insert, copy, code.dist_ctx);
                break Ok(None);
            }
            if pos == end {
                break Ok(Some(Stop::Done));
            }

            let (dist, push) = if code.dist_ctx == IMPLICIT {
                (d0, false)
            } else {
                if dist_block.left == 0 {
                    *br = self.switch(DISTANCE, &mut dist_block, br.clone());
                    dist_roots = self.distance_roots(dist_block.kind as usize);
                }
                dist_block.left -= 1;
                // A symbol and its extra bits take at most 39.
                if br.available() < 39 {
                    br.refill();
                }
                let value = decode(dist_roots[usize::from(code.dist_ctx & 3)], sub, br);
                match self.dist_of(value, [d0, d1, d2, d3], br) {
                    Ok(dist) => dist,
                    Err(e) => break Err(e),
                }
            };
            let (max, len) = (window.min(pos + before), copy as usize);
            if dist as usize <= max && len <= end - pos {
                copy_match(buf, pos, dist as usize, len);
                pos += len;
                if push {
                    (d0, d1, d2, d3) = (dist, d0, d1, d2);
                }
            } else {
                match copy_or_word(buf, pos, end, max, dist, copy) {
                    Ok((n, _)) => pos += n,
                    Err(e) => break Err(e),
                }
            }
            if pos == end {
                break Ok(Some(Stop::Done));
            }
        };
        out.pos = pos;
        st.blocks = [lit_block, cmd_block, dist_block];
        st.dists = [d0, d1, d2, d3];
        *reader = local;
        result
    }

    /// The root table of tree `index` of `trees`.
    #[inline(always)]
    fn root(&self, trees: &[usize], index: usize) -> &Root {
        &self.tables.roots[trees[index]]
    }

    /// The root tables of distance block type `kind`, by distance context.
    fn distance_roots(&self, kind: usize) -> [&Root; 4] {
        core::array::from_fn(|ctx| {
            self.root(
                &self.distance_trees,
                usize::from(self.distance_map[4 * kind + ctx]),
            )
        })
    }

    /// The codes of literal block type `kind`.
    fn literal_codes(&self, kind: usize) -> LiteralCodes<'_> {
        let roots = &self.tables.roots;
        let lut = &CONTEXT_LUT[usize::from(self.modes[kind])];
        if let Some(single) = self.literal_single[kind] {
            let root = &roots[single];
            return LiteralCodes {
                single: Some(root),
                lut,
                roots: [root; 64],
            };
        }
        let codes = &self.literal_tables[64 * kind..64 * kind + 64];
        LiteralCodes {
            single: None,
            lut,
            roots: core::array::from_fn(|ctx| &roots[codes[ctx] as usize]),
        }
    }

    /// The distance of what a distance symbol decoded to (see
    /// `dist_value`), reading its extra bits, and whether it goes on the
    /// last distances.
    #[inline(always)]
    fn dist_of(
        &self,
        value: usize,
        [d0, d1, d2, d3]: [u32; 4],
        br: &mut BitReader<'_>,
    ) -> Result<(u32, bool), Error> {
        #[allow(clippy::cast_possible_truncation)] // < 25
        let extra = br.bits((value >> 10) as u32);
        let symbol = value & 1023;
        let ndirect = self.ndirect as usize;
        if symbol < 16 {
            let base = match SHORT_DIST_INDEX[symbol] {
                0 => d0,
                1 => d1,
                2 => d2,
                _ => d3,
            };
            let dist = i64::from(base) + i64::from(SHORT_DIST_DELTA[symbol]);
            let dist = u32::try_from(dist)
                .ok()
                .filter(|&d| d > 0)
                .ok_or(Error::InvalidData)?;
            Ok((dist, symbol != 0))
        } else if symbol < 16 + ndirect {
            #[allow(clippy::cast_possible_truncation)] // < 136
            Ok(((symbol - 15) as u32, true))
        } else {
            let c = self.dist_codes[symbol - 16 - ndirect];
            Ok((c.base + (extra << self.npostfix), true))
        }
    }

    #[inline(always)]
    fn step(
        &self,
        st: &mut State,
        br: &mut BitReader<'_>,
        out: &mut Output<'_>,
        checked: bool,
    ) -> Result<Option<Stop>, Error> {
        match st.phase {
            Phase::Command => {
                if out.pos >= out.pause {
                    return Ok(Some(Stop::Pause));
                }
                self.command(st, br, out)?;
                st.phase = Phase::Literals;
            }
            Phase::Literals => {
                self.literals(st, br, out, checked);
                if st.insert == 0 {
                    if out.pos == out.end {
                        st.phase = Phase::Command;
                        return Ok(Some(Stop::Done));
                    }
                    st.phase = Phase::Distance;
                }
            }
            Phase::Distance => {
                self.distance(st, br, out)?;
                st.phase = Phase::Command;
                if out.pos == out.end {
                    return Ok(Some(Stop::Done));
                }
            }
        }
        Ok(None)
    }

    /// Reads a command's insert-and-copy lengths.
    #[inline(always)]
    fn command(
        &self,
        st: &mut State,
        br: &mut BitReader<'_>,
        out: &Output<'_>,
    ) -> Result<(), Error> {
        let block = &mut st.blocks[COMMAND];
        if block.left == 0 {
            *br = self.switch(COMMAND, block, br.clone());
        }
        block.left -= 1;
        br.refill();
        let tree = self.command_trees[block.kind as usize];
        #[allow(clippy::cast_possible_truncation)] // < 2^20
        let value = self.tables.decode(tree, br) as u32;
        let code = COMMANDS[value as usize & (COMMANDS.len() - 1)];
        br.refill();
        st.insert = code.insert_base + br.bits(value >> 10 & 31);
        st.copy = code.copy_base + br.bits(value >> 15);
        st.dist_ctx = code.dist_ctx;
        if st.insert as usize > out.end - out.pos {
            return Err(Error::InvalidData);
        }
        Ok(())
    }

    /// Decodes the command's literals: one if `checked`, else as many as
    /// the input's margin allows.
    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)] // literals < 256
    fn literals(
        &self,
        st: &mut State,
        br: &mut BitReader<'_>,
        out: &mut Output<'_>,
        checked: bool,
    ) {
        let dst = &mut *out.dst;
        let mut pos = out.pos;
        let block = &mut st.blocks[LITERAL];
        while st.insert > 0 {
            if block.left == 0 {
                *br = self.switch(LITERAL, block, br.clone());
            }
            let kind = block.kind as usize;
            let n = if checked {
                1
            } else {
                st.insert.min(block.left) as usize
            };
            // 56 bits after a refill hold three codewords.
            let per_refill = if checked { 1 } else { 3 };
            let start = pos;
            let end = pos + n;
            if let Some(table) = self.literal_single[kind] {
                while pos < end && (checked || br.has_margin()) {
                    br.refill();
                    for _ in 0..per_refill.min(end - pos) {
                        dst[pos] = self.tables.decode(table, br) as u8;
                        pos += 1;
                    }
                }
            } else {
                let lut = &CONTEXT_LUT[usize::from(self.modes[kind])];
                let Some(tables) = self.literal_tables[64 * kind..].first_chunk::<64>() else {
                    break;
                };
                let mut p1 = if pos > 0 { dst[pos - 1] } else { 0 };
                let mut p2 = if pos > 1 { dst[pos - 2] } else { 0 };
                while pos < end && (checked || br.has_margin()) {
                    br.refill();
                    for _ in 0..per_refill.min(end - pos) {
                        let ctx = lut[usize::from(p1)] | lut[256 + usize::from(p2)];
                        let table = tables[usize::from(ctx & 63)] as usize;
                        let byte = self.tables.decode(table, br) as u8;
                        dst[pos] = byte;
                        pos += 1;
                        p2 = p1;
                        p1 = byte;
                    }
                }
            }
            let done = (pos - start) as u32;
            st.insert -= done;
            block.left -= done;
            if pos < end || checked {
                break;
            }
        }
        out.pos = pos;
    }

    #[inline(always)]
    fn distance(
        &self,
        st: &mut State,
        br: &mut BitReader<'_>,
        out: &mut Output<'_>,
    ) -> Result<(), Error> {
        let (dist, push) = if st.dist_ctx == IMPLICIT {
            (st.dists[0], false)
        } else {
            let block = &mut st.blocks[DISTANCE];
            if block.left == 0 {
                *br = self.switch(DISTANCE, block, br.clone());
            }
            block.left -= 1;
            br.refill();
            let index = 4 * block.kind as usize + usize::from(st.dist_ctx);
            let tree = self.distance_trees[usize::from(self.distance_map[index])];
            let value = self.tables.decode(tree, br);
            self.dist_of(value, st.dists, br)?
        };
        let max = out.window.min(out.pos + out.before);
        let (n, copied) = copy_or_word(out.dst, out.pos, out.end, max, dist, st.copy)?;
        out.pos += n;
        if push && copied {
            st.dists = [dist, st.dists[0], st.dists[1], st.dists[2]];
        }
        Ok(())
    }
}

/// A literal block type's codes: one per context, under `lut`'s mode.
struct LiteralCodes<'a> {
    /// The code every context shares, if they do.
    single: Option<&'a Root>,
    lut: &'a [u8; 512],
    roots: [&'a Root; 64],
}

impl LiteralCodes<'_> {
    /// Decodes literals into `dst[pos..]` while the input's margin lasts.
    /// Returns how many.
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // literals < 256
    fn decode(&self, dst: &mut [u8], pos: usize, sub: &[u32], br: &mut BitReader<'_>) -> usize {
        let (history, run) = dst.split_at_mut(pos);
        let mut done = 0;
        match (self.single, self.lut, &self.roots) {
            (Some(root), ..) => {
                // 56 bits after a refill hold three codewords.
                let (triples, _) = run.as_chunks_mut::<3>();
                for triple in triples {
                    if !br.has_margin() {
                        return done;
                    }
                    br.refill();
                    for byte in triple {
                        *byte = decode(root, sub, br) as u8;
                    }
                    done += 3;
                }
                for byte in &mut run[done..] {
                    if !br.has_margin() {
                        break;
                    }
                    br.refill();
                    *byte = decode(root, sub, br) as u8;
                    done += 1;
                }
            }
            (None, lut, roots) => {
                let (mut p1, mut p2) = match *history {
                    [.., p2, p1] => (p1, p2),
                    [p1] => (p1, 0),
                    [] => (0, 0),
                };
                let mut literal = |byte: &mut u8, br: &mut BitReader<'_>| {
                    let ctx = lut[usize::from(p1)] | lut[256 + usize::from(p2)];
                    *byte = decode(roots[usize::from(ctx & 63)], sub, br) as u8;
                    (p2, p1) = (p1, *byte);
                };
                let (triples, _) = run.as_chunks_mut::<3>();
                for triple in triples {
                    if !br.has_margin() {
                        return done;
                    }
                    br.refill();
                    for byte in triple {
                        literal(byte, br);
                    }
                    done += 3;
                }
                for byte in &mut run[done..] {
                    if !br.has_margin() {
                        break;
                    }
                    br.refill();
                    literal(byte, br);
                    done += 1;
                }
            }
        }
        done
    }
}

/// Writes static dictionary word `word_id` of length `len` (§8) at
/// `dst[pos..]`, before `end`. Returns its transformed length.
fn dictionary_word(
    dst: &mut [u8],
    pos: usize,
    end: usize,
    word_id: usize,
    len: usize,
) -> Result<usize, Error> {
    if !(MIN_WORD_LEN..=MAX_WORD_LEN).contains(&len) {
        return Err(Error::InvalidData);
    }
    let bits = NDBITS[len];
    let transform = word_id >> bits;
    if transform >= NUM_TRANSFORMS {
        return Err(Error::InvalidData);
    }
    let mut word = [0; MAX_TRANSFORMED_LEN];
    let n = transformed_word(len, word_id & ((1 << bits) - 1), transform, &mut word);
    if n > end - pos {
        return Err(Error::InvalidData);
    }
    dst[pos..pos + n].copy_from_slice(&word[..n]);
    Ok(n)
}

#[inline]
fn load8(src: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&src[at..at + 8]);
    u64::from_le_bytes(word)
}

#[inline]
fn store8(dst: &mut [u8], at: usize, word: u64) {
    dst[at..at + 8].copy_from_slice(&word.to_le_bytes());
}

/// Copies `len` bytes from `dist` back in 8- or 16-byte steps, each from
/// bytes already final, writing up to [`WILD`] bytes past them.
#[inline]
fn wild_match(buf: &mut [u8], pos: usize, dist: usize, len: usize) {
    if dist >= 16 {
        let src = pos - dist;
        buf.copy_within(src..src + 16, pos);
        let mut i = 16;
        while i < len {
            buf.copy_within(src + i..src + i + 16, pos + i);
            i += 16;
        }
        return;
    }
    wild_short_match(buf, pos, dist, len);
}

/// [`wild_match`] for `dist` < 16.
fn wild_short_match(buf: &mut [u8], pos: usize, dist: usize, len: usize) {
    let (mut i, mut back) = (0, dist);
    if dist < 8 {
        // Repeat the pattern over a word, then copy from the smallest
        // multiple of `dist` that is at least 8 back. The pattern's copies
        // are `8 * dist` bits apart, so multiplying adds no carries.
        const BACK: [usize; 8] = [0, 8, 8, 9, 8, 10, 12, 14];
        const REPEAT: [u64; 8] = {
            let mut repeat = [0; 8];
            let mut dist = 1;
            while dist < 8 {
                let mut shift = 0;
                while shift < 64 {
                    repeat[dist] |= 1 << shift;
                    shift += 8 * dist;
                }
                dist += 1;
            }
            repeat
        };
        let pattern = load8(buf, pos - dist) & ((1 << (8 * dist)) - 1);
        store8(buf, pos, pattern.wrapping_mul(REPEAT[dist]));
        (i, back) = (8, BACK[dist]);
    }
    while i < len {
        let word = load8(buf, pos + i - back);
        store8(buf, pos + i, word);
        i += 8;
    }
}

/// Copies `len` bytes from `dist` back to `buf[pos..end]`, or if `dist`
/// is past `max`, writes the static dictionary word it names. Returns how
/// many bytes it wrote, and whether they were a copy.
#[inline]
fn copy_or_word(
    buf: &mut [u8],
    pos: usize,
    end: usize,
    max: usize,
    dist: u32,
    len: u32,
) -> Result<(usize, bool), Error> {
    let (dist, len) = (dist as usize, len as usize);
    if dist > max {
        return Ok((dictionary_word(buf, pos, end, dist - max - 1, len)?, false));
    }
    if len > end - pos {
        return Err(Error::InvalidData);
    }
    copy_match(buf, pos, dist, len);
    Ok((len, true))
}

/// Copies `len` bytes from `dist` back, `dist` at most `pos`.
#[inline]
fn copy_match(buf: &mut [u8], pos: usize, dist: usize, len: usize) {
    if pos + len + WILD <= buf.len() {
        wild_match(buf, pos, dist, len);
    } else {
        exact_match(buf, pos, dist, len);
    }
}

/// Copies `len` bytes from `dist` back, writing nothing past them.
fn exact_match(buf: &mut [u8], pos: usize, dist: usize, len: usize) {
    let src = pos - dist;
    if dist >= len {
        buf.copy_within(src..src + len, pos);
    } else {
        for i in 0..len {
            buf[pos + i] = buf[src + i];
        }
    }
}
