//! Literal context modeling (RFC 7932 §7): which context mode a meta-block
//! uses, and which of its 64 contexts share a prefix code.
//!
//! The mode is the one whose contexts' histograms cost fewest bits apart.
//! Its contexts are then merged greedily: from a sample of the input, each
//! context joins the cluster it adds fewest bits to; from all literals, the
//! pair that costs fewest extra bits together merges first, while merging
//! saves bits.

use alloc::vec;
use alloc::vec::Vec;

use super::bitwriter::BitWriter;
use super::huffman::{build_code, write_code};
use crate::tables::CONTEXT_LUT;

/// `log2(1 + i / 256)` in 1/65536ths of a bit, by binary long division of
/// the logarithm: square, and halve when past 2.
#[allow(clippy::cast_possible_truncation)] // < 2^17
static LOG2_FRAC: [u32; 257] = {
    let mut table = [0; 257];
    let mut i = 0;
    while i <= 256 {
        // 1 + i / 256 in 32-bit fixed point.
        let mut x = (256 + i as u64) << 24;
        let mut result = 0;
        let mut bit = 1 << 15;
        while bit > 0 {
            x = ((x as u128 * x as u128) >> 32) as u64;
            if x >= 2 << 32 {
                x >>= 1;
                result |= bit;
            }
            bit >>= 1;
        }
        table[i] = if i == 256 { 1 << 16 } else { result };
        i += 1;
    }
    table
};

/// `n * log2(n)` in 1/65536ths of a bit.
#[inline]
fn n_log2_n(n: u32) -> u64 {
    // Branch-free: 0 and 1 both give 0.
    let x = n | 1;
    let shift = x.leading_zeros();
    let frac = (x << shift) >> 23 & 0xFF;
    u64::from(n) * ((u64::from(31 - shift) << 16) + u64::from(LOG2_FRAC[frac as usize]))
}

/// A histogram of literals.
#[derive(Clone)]
pub(super) struct Histogram {
    pub(super) counts: [u32; 256],
    pub(super) total: u32,
}

impl Histogram {
    pub(super) const EMPTY: Self = Self {
        counts: [0; 256],
        total: 0,
    };

    /// Bits to code these literals with their own prefix code, and an
    /// estimate of the code's description, in 1/65536ths.
    fn cost(&self) -> u64 {
        if self.total == 0 {
            return 0;
        }
        let (mut sum, mut used) = (0, 0);
        for &n in self.counts.iter().filter(|&&n| n != 0) {
            sum += n_log2_n(n);
            used += 1;
        }
        n_log2_n(self.total).saturating_sub(sum) + ((20 + 5 * used) << 16)
    }

    /// The cost of `a` and `b` merged.
    fn cost_of(a: &[u32; 256], b: &[u32; 256]) -> u64 {
        let (mut total, mut sum, mut used) = (0, 0, 0);
        for (&a, &b) in a.iter().zip(b) {
            let n = a + b;
            total += n;
            sum += n_log2_n(n);
            used += u64::from(n != 0);
        }
        if total == 0 {
            return 0;
        }
        n_log2_n(total).saturating_sub(sum) + ((20 + 5 * used) << 16)
    }

    fn add(&mut self, other: &Self) {
        for (a, b) in self.counts.iter_mut().zip(&other.counts) {
            *a += b;
        }
        self.total += other.total;
    }
}

/// The literal histograms of a meta-block, by context under each mode.
pub(super) type ModeHistograms = [Vec<Histogram>; 4];

/// Bytes between the ones [`sample_mode`] looks at.
const SAMPLE_STRIDE: usize = 64;

/// The most clusters [`ContextModel::assign`] makes.
pub(super) const MAX_ASSIGNED: usize = 16;

/// What a sampled byte counts as.
const SAMPLE_WEIGHT: u32 = 64;

/// Sets `model` to the context mode and clusters that `data[start..]`'s
/// bytes favor, judged from every [`SAMPLE_STRIDE`]th byte. `scratch` holds the sample's histograms,
/// and is left empty.
#[allow(clippy::cast_possible_truncation)] // < 4
pub(super) fn sample_model(
    data: &[u8],
    start: usize,
    scratch: &mut ModeHistograms,
    model: &mut ContextModel,
) {
    for pos in (start.max(2)..data.len()).step_by(SAMPLE_STRIDE) {
        let (p1, p2, b) = (data[pos - 1], data[pos - 2], data[pos]);
        for (mode, lut) in scratch.iter_mut().zip(&CONTEXT_LUT) {
            let ctx = lut[usize::from(p1)] | lut[256 + usize::from(p2)];
            let h = &mut mode[usize::from(ctx & 63)];
            h.counts[usize::from(b)] += SAMPLE_WEIGHT;
            h.total += SAMPLE_WEIGHT;
        }
    }
    let mode = best_mode(scratch);
    model.assign(mode as u8, &scratch[mode]);
    for mode in scratch.iter_mut() {
        mode.fill(Histogram::EMPTY);
    }
}

/// The mode whose contexts' histograms cost fewest bits apart.
fn best_mode(histograms: &ModeHistograms) -> usize {
    let split = |mode: &Vec<Histogram>| mode.iter().map(Histogram::cost).sum::<u64>();
    histograms
        .iter()
        .enumerate()
        .min_by_key(|(_, h)| split(h))
        .map_or(2, |(mode, _)| mode)
}

/// The bits `h`, whose used symbols are `symbols`, adds to `cluster`'s cost.
fn added_cost(cluster: &Histogram, h: &Histogram, symbols: &[u8]) -> u64 {
    let total = n_log2_n(cluster.total + h.total) - n_log2_n(cluster.total);
    let (mut sum, mut new) = (0, 0);
    for &s in symbols {
        let a = cluster.counts[usize::from(s)];
        sum += n_log2_n(a + h.counts[usize::from(s)]) - n_log2_n(a);
        new += u64::from(a == 0);
    }
    total.saturating_sub(sum) + ((5 * new) << 16)
}

/// A meta-block's literal context model.
pub(super) struct ContextModel {
    pub(super) mode: u8,
    /// Each context's cluster.
    pub(super) map: [u8; 64],
    /// Each cluster's literals.
    pub(super) clusters: Vec<Histogram>,
}

impl ContextModel {
    /// The model of `histograms`: the best mode, its contexts merged a pair
    /// at a time.
    #[allow(clippy::cast_possible_truncation)] // < 4
    pub(super) fn choose(histograms: &ModeHistograms, model: &mut Self) {
        let mode = best_mode(histograms);
        model.mode = mode as u8;
        model.merge_pairs(&histograms[mode]);
    }

    /// Clusters `contexts`: one cluster per used context, then the pair
    /// that saves the most bits merged, while any saves bits.
    fn merge_pairs(&mut self, contexts: &[Histogram]) {
        let clusters = &mut self.clusters;
        clusters.clear();
        let mut members: Vec<u64> = Vec::new();
        for (ctx, h) in contexts.iter().enumerate() {
            if h.total > 0 {
                clusters.push(h.clone());
                members.push(1 << ctx);
            }
        }
        let n = clusters.len();
        let mut costs: Vec<u64> = clusters.iter().map(Histogram::cost).collect();
        let mut gain = vec![[i64::MIN; 64]; 64];
        let pair_gain = |clusters: &[Histogram], costs: &[u64], i: usize, j: usize| {
            let merged = Histogram::cost_of(&clusters[i].counts, &clusters[j].counts);
            (costs[i] + costs[j]).cast_signed() - merged.cast_signed()
        };
        for (i, row) in gain.iter_mut().enumerate().take(n) {
            for (j, g) in row.iter_mut().enumerate().take(n).skip(i + 1) {
                *g = pair_gain(clusters, &costs, i, j);
            }
        }
        let mut alive: u64 = if n == 64 { !0 } else { (1 << n) - 1 };
        loop {
            let mut best = (0, 0, 0);
            for (i, row) in gain.iter().enumerate().take(n) {
                for (j, &g) in row.iter().enumerate().take(n).skip(i + 1) {
                    if alive >> i & alive >> j & 1 != 0 && g > best.2 {
                        best = (i, j, g);
                    }
                }
            }
            let (i, j, best_gain) = best;
            if best_gain <= 0 {
                break;
            }
            let (head, tail) = clusters.split_at_mut(j);
            head[i].add(&tail[0]);
            members[i] |= members[j];
            alive &= !(1 << j);
            costs[i] = clusters[i].cost();
            for k in (0..n).filter(|&k| k != i && alive >> k & 1 != 0) {
                let (lo, hi) = (i.min(k), i.max(k));
                gain[lo][hi] = pair_gain(clusters, &costs, lo, hi);
            }
        }
        let mut k = 0;
        clusters.retain(|_| {
            k += 1;
            alive >> (k - 1) & 1 != 0
        });
        let mut k = 0;
        members.retain(|_| {
            k += 1;
            alive >> (k - 1) & 1 != 0
        });
        self.number(&members);
    }

    /// The model of `contexts` under `mode`, clustered in one pass: each
    /// context, the most used first, joins the cluster it adds fewest bits
    /// to, or starts one if that costs less.
    pub(super) fn assign(&mut self, mode: u8, contexts: &[Histogram]) {
        self.mode = mode;
        let mut order: Vec<usize> = (0..contexts.len())
            .filter(|&c| contexts[c].total > 0)
            .collect();
        order.sort_unstable_by_key(|&c| core::cmp::Reverse(contexts[c].total));
        let clusters = &mut self.clusters;
        clusters.clear();
        let mut members: Vec<u64> = Vec::new();
        let mut symbols: Vec<u8> = Vec::new();
        for ctx in order {
            let h = &contexts[ctx];
            let own = h.cost();
            symbols.clear();
            symbols.extend((0..=255u8).filter(|&s| h.counts[usize::from(s)] != 0));
            let full = clusters.len() >= MAX_ASSIGNED;
            let best = clusters
                .iter()
                .map(|c| added_cost(c, h, &symbols))
                .enumerate()
                .min_by_key(|&(_, extra)| extra)
                .filter(|&(_, extra)| full || extra < own);
            if let Some((k, _)) = best {
                clusters[k].add(h);
                members[k] |= 1 << ctx;
            } else {
                clusters.push(h.clone());
                members.push(1 << ctx);
            }
        }
        self.number(&members);
    }

    /// Numbers the clusters, whose contexts are `members`, by their first
    /// context, for a cheaper map, and maps each context to its cluster.
    #[allow(clippy::cast_possible_truncation)] // < 64
    fn number(&mut self, members: &[u64]) {
        if self.clusters.is_empty() {
            self.clusters.push(Histogram::EMPTY);
            self.map = [0; 64];
            return;
        }
        let mut order: Vec<usize> = (0..members.len()).collect();
        order.sort_by_key(|&k| members[k].trailing_zeros());
        self.map = [0; 64];
        for (index, &k) in order.iter().enumerate() {
            for (ctx, cluster) in self.map.iter_mut().enumerate() {
                if members[k] >> ctx & 1 != 0 {
                    *cluster = index as u8;
                }
            }
        }
        let numbered: Vec<Histogram> = order.iter().map(|&k| self.clusters[k].clone()).collect();
        self.clusters = numbered;
    }
}

/// Writes a tree count from 1 to 256 in its variable-length code (§9.2).
pub(super) fn write_count(w: &mut BitWriter, count: usize) {
    match count {
        1 => w.write(0, 1),
        2 => w.write(1, 4),
        _ => {
            let n = (count - 1).ilog2();
            w.write(u64::from(1 | (n << 1)), 4);
            w.write((count - 1 - (1 << n)) as u64, n);
        }
    }
}

/// Writes `map`, a context map of values below `trees` (§7.3): moved to
/// front, its zeros run-length coded, and prefix coded.
#[allow(clippy::cast_possible_truncation)] // < 2^9
pub(super) fn write_context_map(w: &mut BitWriter, map: &[u8], trees: usize) {
    let mut mtf: [u8; 256] = core::array::from_fn(|i| i as u8);
    let values: Vec<usize> = map
        .iter()
        .map(|&v| {
            let index = mtf.iter().position(|&m| m == v).unwrap_or(0);
            mtf.copy_within(..index, 1);
            mtf[0] = v;
            index
        })
        .collect();

    let longest = values
        .split(|&v| v != 0)
        .map(<[usize]>::len)
        .max()
        .unwrap_or(0);
    let rle_max = if longest >= 2 {
        longest.ilog2().min(16) as usize
    } else {
        0
    };
    // (symbol, extra bits, their count)
    let mut tokens: Vec<(usize, u32, u32)> = Vec::new();
    let mut i = 0;
    while i < values.len() {
        if values[i] != 0 {
            tokens.push((values[i] + rle_max, 0, 0));
            i += 1;
            continue;
        }
        let mut run = values[i..].iter().take_while(|&&v| v == 0).count();
        i += run;
        while run > 0 {
            if run == 1 || rle_max == 0 {
                tokens.push((0, 0, 0));
                run -= 1;
                continue;
            }
            let code = run.ilog2().min(rle_max as u32);
            let take = run.min((2 << code) - 1);
            tokens.push((code as usize, (take - (1 << code)) as u32, code));
            run -= take;
        }
    }

    let alphabet = trees + rle_max;
    let mut freqs = [0u32; 256 + 16];
    for &(symbol, _, _) in &tokens {
        freqs[symbol] += 1;
    }
    let (mut lens, mut codes) = ([0u8; 256 + 16], [0u16; 256 + 16]);
    build_code(
        &freqs[..alphabet],
        15,
        &mut lens[..alphabet],
        &mut codes[..alphabet],
    );
    if rle_max == 0 {
        w.write(0, 1);
    } else {
        w.write(1, 1);
        w.write(rle_max as u64 - 1, 4);
    }
    write_code(w, &freqs[..alphabet], &lens[..alphabet]);
    for (symbol, extra, bits) in tokens {
        w.write(codes[symbol].into(), lens[symbol].into());
        w.write(extra.into(), bits);
    }
    w.write(1, 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngExt;

    #[test]
    fn log2_is_close() {
        let mut rng = rand::rng();
        for _ in 0..10_000 {
            let n: u32 = rng.random_range(1..1 << 24);
            let exact = f64::from(n) * f64::from(n).log2();
            #[allow(clippy::cast_precision_loss)] // a check to 1e-5
            let approx = n_log2_n(n) as f64 / 65536.0;
            assert!((exact - approx).abs() <= f64::from(n) * 0.006 + 1e-3, "{n}");
        }
    }
}
