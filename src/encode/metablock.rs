//! Meta-blocks (RFC 7932 §9.2, §9.3): sequences into commands, their
//! prefix codes, and the bits of both.
//!
//! A meta-block has one block type per category, no postfix or direct
//! distance codes, and one distance tree. Its literals have one tree, or
//! with context modeling a tree per cluster of contexts. One that doesn't
//! shrink is stored uncompressed.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use super::bitwriter::{BitWriter, FixedWriter};
use super::context::{
    ContextModel, Histogram, MAX_ASSIGNED, ModeHistograms, sample_model, write_context_map,
    write_count,
};
use super::huffman::{build_code, write_code};
use super::lz::Seq;
use crate::tables::{
    CONTEXT_LUT, COPY_BASE, COPY_EXTRA, INSERT_BASE, INSERT_EXTRA, MAX_CODE_LEN, NUM_COMMAND_SYMS,
};

/// Distance symbols with no postfix or direct codes.
const NUM_DIST_SYMS: usize = 16 + 48;
/// `Command::dist_code` of a command whose distance isn't written.
const NO_DIST: u16 = u16::MAX;

#[derive(Clone, Copy)]
struct Command {
    insert: u32,
    copy: u32,
    /// The insert length's extra bits, then the copy length's.
    len_extra: u64,
    dist_extra: u32,
    code: u16,
    dist_code: u16,
    len_bits: u8,
    dist_bits: u8,
}

impl Command {
    fn new(insert: u32, copy: u32, reuse: bool) -> Self {
        let (i, c) = (insert_code(insert), copy_code(copy));
        let (iu, cu) = (usize::from(i), usize::from(c));
        let insert_bits = INSERT_EXTRA[iu];
        Self {
            insert,
            copy,
            len_extra: u64::from(insert - INSERT_BASE[iu])
                | u64::from(copy - COPY_BASE[cu]) << insert_bits,
            dist_extra: 0,
            code: command_code(i, c, reuse),
            dist_code: NO_DIST,
            len_bits: insert_bits + COPY_EXTRA[cu],
            dist_bits: 0,
        }
    }
}

/// The insert length code of `len` (§5).
#[allow(clippy::cast_possible_truncation)] // < 24
const fn insert_code(len: u32) -> u8 {
    if len < 6 {
        len as u8
    } else if len < 130 {
        let bits = (len - 2).ilog2() - 1;
        ((bits << 1) + ((len - 2) >> bits) + 2) as u8
    } else if len < 2114 {
        ((len - 66).ilog2() + 10) as u8
    } else if len < 6210 {
        21
    } else if len < 22594 {
        22
    } else {
        23
    }
}

/// The copy length code of `len` >= 2 (§5).
#[allow(clippy::cast_possible_truncation)] // < 24
const fn copy_code(len: u32) -> u8 {
    if len < 10 {
        (len - 2) as u8
    } else if len < 134 {
        let bits = (len - 6).ilog2() - 1;
        ((bits << 1) + ((len - 6) >> bits) + 4) as u8
    } else if len < 2118 {
        ((len - 70).ilog2() + 12) as u8
    } else {
        23
    }
}

/// The insert-and-copy symbol of an insert and a copy code: in the cells
/// that reuse the last distance if `reuse` and they fit (§5).
fn command_code(insert: u8, copy: u8, reuse: bool) -> u16 {
    let low = u16::from(insert & 7) << 3 | u16::from(copy & 7);
    if reuse && insert < 8 && copy < 16 {
        return if copy < 8 { low } else { 64 + low };
    }
    let cell = match (insert >> 3, copy >> 3) {
        (0, 0) => 2,
        (0, 1) => 3,
        (1, 0) => 4,
        (1, 1) => 5,
        (0, _) => 6,
        (_, 0) => 7,
        (1, _) => 8,
        (_, 1) => 9,
        _ => 10,
    };
    cell * 64 + low
}

/// The distance code of `dist` with no postfix or direct codes: its
/// symbol, extra bits and their count (§4).
#[allow(clippy::cast_possible_truncation)] // < 64
const fn dist_code(dist: u32) -> (u16, u32, u8) {
    let x = dist + 3;
    let bits = x.ilog2() - 1;
    let prefix = (x >> bits) & 1;
    let code = 16 + 2 * (bits - 1) + prefix;
    (code as u16, x - ((2 + prefix) << bits), bits as u8)
}

/// The short code of `dist` among the last distances, if it has one: the
/// first of the 16 that matches (§4).
#[inline]
#[allow(clippy::cast_possible_truncation)] // < 16
fn short_code(dist: u32, dists: &[u32; 4]) -> Option<u16> {
    // Codes 4 to 9 are the last distance -1, +1, ..., +3; 10 to 15 the
    // second to last's.
    const NEAR: [u16; 7] = [8, 6, 4, 0, 5, 7, 9];
    let near = |last: u32, first: u16| {
        // `dist - last + 3`, which is in 0..7 if `dist` is within 3.
        let index = dist.wrapping_sub(last).wrapping_add(3) as usize;
        NEAR.get(index).map(|&code| code + first)
    };
    match dist {
        _ if dist == dists[0] => Some(0),
        _ if dist == dists[1] => Some(1),
        _ if dist == dists[2] => Some(2),
        _ if dist == dists[3] => Some(3),
        _ => near(dists[0], 0).or_else(|| near(dists[1], 6)),
    }
}

/// The nibbles of a meta-block length field for `len` bytes.
const fn nibbles(len: usize) -> u32 {
    if len <= 1 << 16 {
        4
    } else if len <= 1 << 20 {
        5
    } else {
        6
    }
}

/// Where a meta-block of `len` bytes ends if it's stored uncompressed from
/// bit `start`: after the stream's end if `last`.
pub(super) const fn raw_end(start: usize, len: usize, last: bool) -> usize {
    let header = 4 + 4 * nibbles(len) as usize;
    let end = (start + header).div_ceil(8) * 8 + 8 * len;
    if last { (end + 2).div_ceil(8) * 8 } else { end }
}

/// A prefix code over `N` symbols.
struct Code<const N: usize> {
    freqs: [u32; N],
    lens: [u8; N],
    codes: [u16; N],
}

impl<const N: usize> Code<N> {
    const fn new() -> Self {
        Self {
            freqs: [0; N],
            lens: [0; N],
            codes: [0; N],
        }
    }

    fn build(&mut self) {
        build_code(&self.freqs, MAX_CODE_LEN, &mut self.lens, &mut self.codes);
    }

    /// Adds `symbol`'s codeword to `w`, unflushed.
    #[inline]
    fn put(&self, w: &mut FixedWriter<'_>, symbol: usize) {
        w.put(self.codes[symbol].into(), self.lens[symbol].into());
    }
}

/// How a meta-block's literals are modeled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Modeling {
    /// By context under the mode a sample of the input favors, the
    /// contexts clustered in one pass.
    Sampled,
    /// By context under each mode, the best mode's contexts clustered a
    /// pair at a time.
    Full,
}

/// A meta-block's literal histograms, as its [`Modeling`] counts them.
enum Literals {
    /// Room for a sample's histograms; the literals are counted into the
    /// model's clusters.
    Sampled(ModeHistograms, Box<[[u32; 256]; MAX_ASSIGNED]>),
    Full(ModeHistograms),
}

fn mode_histograms() -> ModeHistograms {
    core::array::from_fn(|_| vec![Histogram::EMPTY; 64])
}

/// Encodes meta-blocks, keeping its buffers between them.
pub(super) struct MetaEncoder {
    commands: Vec<Command>,
    literals: Literals,
    model: ContextModel,
    literal_codes: Vec<Code<256>>,
    command_code: Box<Code<NUM_COMMAND_SYMS>>,
    dist_code: Code<NUM_DIST_SYMS>,
}

impl MetaEncoder {
    pub(super) fn new(modeling: Modeling) -> Self {
        Self {
            commands: Vec::new(),
            literals: match modeling {
                Modeling::Sampled => {
                    Literals::Sampled(mode_histograms(), Box::new([[0; 256]; MAX_ASSIGNED]))
                }
                Modeling::Full => Literals::Full(mode_histograms()),
            },
            model: ContextModel {
                mode: 0,
                map: [0; 64],
                clusters: Vec::new(),
            },
            literal_codes: Vec::new(),
            command_code: Box::new(Code::new()),
            dist_code: Code::new(),
        }
    }

    /// Writes `data[start..]`, whose matches are `seqs`, as a meta-block
    /// (the stream's last if `last`). `dists` are the last distances, from
    /// meta-block to meta-block.
    pub(super) fn write(
        &mut self,
        data: &[u8],
        start: usize,
        seqs: &[Seq],
        last: bool,
        dists: &mut [u32; 4],
        w: &mut BitWriter,
    ) {
        let end = data.len();
        let len = end - start;
        let mark = w.mark();
        let raw = raw_end(w.bit_len(), len, last);
        let mut cache = *dists;
        if let Literals::Sampled(sample, _) = &mut self.literals {
            sample_model(data, start, sample, &mut self.model);
        }
        self.commands(data, start, end, seqs, &mut cache);
        self.write_compressed(data, start, len, last, w);
        let compressed = if last {
            w.bit_len().div_ceil(8) * 8
        } else {
            w.bit_len()
        };
        if compressed <= raw {
            *dists = cache;
            return;
        }
        w.rewind(mark);
        let nibbles = nibbles(len);
        w.write(0, 1);
        w.write(u64::from(nibbles - 4), 2);
        w.write(len as u64 - 1, 4 * nibbles);
        w.write(1, 1);
        w.align();
        w.write_bytes(&data[start..end]);
        if last {
            w.write(3, 2);
        }
    }

    /// Turns `seqs` into commands and counts their symbols.
    #[allow(clippy::cast_possible_truncation)] // lengths < 2^24
    fn commands(
        &mut self,
        data: &[u8],
        start: usize,
        end: usize,
        seqs: &[Seq],
        dists: &mut [u32; 4],
    ) {
        self.commands.clear();
        self.command_code.freqs.fill(0);
        self.dist_code.freqs.fill(0);
        self.count_literals(data, start, seqs);
        let mut pos = start;
        for seq in seqs {
            let (dist, extra, bits) = short_code(seq.offset, dists)
                .map_or_else(|| dist_code(seq.offset), |code| (code, 0, 0));
            if dist != 0 {
                *dists = [seq.offset, dists[0], dists[1], dists[2]];
            }
            let mut cmd = Command::new(seq.lit_len, seq.match_len, dist == 0);
            self.command_code.freqs[usize::from(cmd.code)] += 1;
            if cmd.code >= 128 {
                self.dist_code.freqs[usize::from(dist)] += 1;
                (cmd.dist_code, cmd.dist_extra, cmd.dist_bits) = (dist, extra, bits);
            }
            self.commands.push(cmd);
            pos += (seq.lit_len + seq.match_len) as usize;
        }
        if pos < end {
            // The last literals: the meta-block ends before the copy.
            let cmd = Command::new((end - pos) as u32, 2, true);
            self.command_code.freqs[usize::from(cmd.code)] += 1;
            self.commands.push(cmd);
        }
    }

    /// Counts the literals of `data[start..]`, whose matches are `seqs`.
    fn count_literals(&mut self, data: &[u8], start: usize, seqs: &[Seq]) {
        match &mut self.literals {
            Literals::Sampled(_, counts) if self.model.clusters.len() == 1 => {
                count_plain(data, start, seqs, &mut counts[0]);
            }
            Literals::Sampled(_, counts) => {
                let lut = &CONTEXT_LUT[usize::from(self.model.mode)];
                let map = &self.model.map;
                for_each_run(data, start, seqs, |pos, run| {
                    let (mut p1, mut p2) = previous_bytes(data, pos);
                    for &b in run {
                        let ctx = lut[usize::from(p1)] | lut[256 + usize::from(p2)];
                        let cluster = usize::from(map[usize::from(ctx & 63)]);
                        counts[cluster % MAX_ASSIGNED][usize::from(b)] += 1;
                        (p2, p1) = (p1, b);
                    }
                });
            }
            Literals::Full(modes) => {
                for_each_run(data, start, seqs, |pos, run| {
                    let (mut p1, mut p2) = previous_bytes(data, pos);
                    for &b in run {
                        for (mode, lut) in modes.iter_mut().zip(&CONTEXT_LUT) {
                            let ctx = lut[usize::from(p1)] | lut[256 + usize::from(p2)];
                            let h = &mut mode[usize::from(ctx & 63)];
                            h.counts[usize::from(b)] += 1;
                            h.total += 1;
                        }
                        (p2, p1) = (p1, b);
                    }
                });
            }
        }
    }

    /// Writes the meta-block's header, codes and commands.
    #[allow(clippy::cast_possible_truncation)] // < 2^24
    fn write_compressed(
        &mut self,
        data: &[u8],
        start: usize,
        len: usize,
        last: bool,
        w: &mut BitWriter,
    ) {
        // The literal model, and a code per cluster.
        match &mut self.literals {
            Literals::Sampled(_, counts) => {
                for (cluster, counts) in self.model.clusters.iter_mut().zip(counts.iter_mut()) {
                    cluster.counts = core::mem::replace(counts, [0; 256]);
                }
            }
            Literals::Full(modes) => {
                ContextModel::choose(modes, &mut self.model);
                for mode in modes.iter_mut() {
                    mode.fill(Histogram::EMPTY);
                }
            }
        }
        let clusters = self.model.clusters.len();
        self.literal_codes.resize_with(clusters, Code::new);
        for (code, cluster) in self.literal_codes.iter_mut().zip(&self.model.clusters) {
            code.freqs = cluster.counts;
            code.build();
        }
        self.command_code.build();
        self.dist_code.build();

        let nibbles = nibbles(len);
        w.write(u64::from(last), 1);
        if last {
            w.write(0, 1);
        }
        w.write(u64::from(nibbles - 4), 2);
        w.write(len as u64 - 1, 4 * nibbles);
        if !last {
            w.write(0, 1);
        }
        // One block type per category; no postfix or direct distance codes.
        w.write(0, 3);
        w.write(0, 6);
        w.write(self.model.mode.into(), 2);
        write_count(w, clusters);
        if clusters > 1 {
            write_context_map(w, &self.model.map, clusters);
        }
        write_count(w, 1);
        for code in &self.literal_codes[..clusters] {
            write_code(w, &code.freqs, &code.lens);
        }
        write_code(w, &self.command_code.freqs, &self.command_code.lens);
        write_code(w, &self.dist_code.freqs, &self.dist_code.lens);

        // A literal's codeword is at most 15 bits; a command's codewords
        // and extra bits 15 + 24 + 24 + 15 + 24.
        let bound = (15 * len + 102 * self.commands.len()).div_ceil(8) + 1;
        let state = {
            let mut fixed = w.fixed(bound);
            self.write_commands(data, start, &mut fixed);
            fixed.state()
        };
        w.end(state);
    }

    /// Writes the commands and their literals.
    #[allow(clippy::cast_possible_truncation)] // < 2^24
    fn write_commands(&self, data: &[u8], start: usize, w: &mut FixedWriter<'_>) {
        let lut = &CONTEXT_LUT[usize::from(self.model.mode)];
        let single = (self.literal_codes.len() == 1).then(|| &self.literal_codes[0]);
        let by_context: [&Code<256>; 64] =
            core::array::from_fn(|ctx| &self.literal_codes[usize::from(self.model.map[ctx])]);
        let mut pos = start;
        for cmd in &self.commands {
            // At most 7 bits are pending after a flush, so 56 fit.
            self.command_code.put(w, cmd.code.into());
            w.flush();
            w.put(cmd.len_extra, cmd.len_bits.into());
            w.flush();
            let literals = &data[pos..pos + cmd.insert as usize];
            if let Some(code) = single {
                let (triples, rest) = literals.as_chunks::<3>();
                for &[a, b, c] in triples {
                    code.put(w, a.into());
                    code.put(w, b.into());
                    code.put(w, c.into());
                    w.flush();
                }
                for &b in rest {
                    code.put(w, b.into());
                }
            } else {
                let (mut p1, mut p2) = previous_bytes(data, pos);
                let mut put = |w: &mut FixedWriter<'_>, b: u8| {
                    let ctx = lut[usize::from(p1)] | lut[256 + usize::from(p2)];
                    by_context[usize::from(ctx & 63)].put(w, b.into());
                    (p2, p1) = (p1, b);
                };
                let (triples, rest) = literals.as_chunks::<3>();
                for &[a, b, c] in triples {
                    put(w, a);
                    put(w, b);
                    put(w, c);
                    w.flush();
                }
                for &b in rest {
                    put(w, b);
                }
            }
            w.flush();
            if cmd.dist_code != NO_DIST {
                self.dist_code.put(w, cmd.dist_code.into());
                w.put(cmd.dist_extra.into(), cmd.dist_bits.into());
                w.flush();
            }
            pos += (cmd.insert + cmd.copy) as usize;
        }
    }
}

fn count_plain(data: &[u8], start: usize, seqs: &[Seq], counts: &mut [u32; 256]) {
    for_each_run(data, start, seqs, |_, run| {
        for &b in run {
            counts[usize::from(b)] += 1;
        }
    });
}

/// Calls `f` with each literal run of `data[start..]`, whose matches are
/// `seqs`, and where it starts.
fn for_each_run(data: &[u8], start: usize, seqs: &[Seq], mut f: impl FnMut(usize, &[u8])) {
    let mut pos = start;
    for seq in seqs {
        f(pos, &data[pos..pos + seq.lit_len as usize]);
        pos += (seq.lit_len + seq.match_len) as usize;
    }
    f(pos, &data[pos..]);
}

/// The two bytes before `data[pos]`, zeros before the stream's start.
const fn previous_bytes(data: &[u8], pos: usize) -> (u8, u8) {
    let p1 = if pos > 0 { data[pos - 1] } else { 0 };
    let p2 = if pos > 1 { data[pos - 2] } else { 0 };
    (p1, p2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{CELL_COPY, CELL_INSERT, SHORT_DIST_DELTA, SHORT_DIST_INDEX};
    use rand::RngExt;

    #[test]
    fn codes_cover_their_lengths() {
        let mut rng = rand::rng();
        for _ in 0..100_000 {
            let len = rng.random_range(0..1 << 24);
            let insert = insert_code(len);
            let i = usize::from(insert);
            assert!((INSERT_BASE[i]..INSERT_BASE[i] + (1 << INSERT_EXTRA[i])).contains(&len));
            let len = len.max(2);
            let copy = copy_code(len);
            let c = usize::from(copy);
            assert!((COPY_BASE[c]..COPY_BASE[c] + (1 << COPY_EXTRA[c])).contains(&len));
            let code = usize::from(command_code(insert, copy, rng.random_bool(0.5)));
            let cell = code >> 6;
            assert_eq!(usize::from(CELL_INSERT[cell]) + (code >> 3 & 7), i);
            assert_eq!(usize::from(CELL_COPY[cell]) + (code & 7), c);

            // The first short code the decoder's formula gives `dist` from.
            let dists = core::array::from_fn(|_| rng.random_range(1..12));
            let dist = rng.random_range(1..16);
            let first = (0..16).find(|&c| {
                i64::from(dists[SHORT_DIST_INDEX[c]]) + i64::from(SHORT_DIST_DELTA[c])
                    == i64::from(dist)
            });
            assert_eq!(short_code(dist, &dists).map(usize::from), first);

            // The decoder's formula with no postfix or direct codes (§4).
            let dist = rng.random_range(1..1 << 24);
            let (code, extra, bits) = dist_code(dist);
            let hcode = u32::from(code) - 16;
            assert_eq!(u32::from(bits), 1 + (hcode >> 1));
            assert_eq!(((2 + (hcode & 1)) << bits) - 4 + extra + 1, dist);
        }
    }
}
