//! What the match finders share: their output, and byte helpers. The
//! match finders are zstd-turbo's, which are libzstd's.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

/// A sequence: `lit_len` literals, then `match_len` bytes from `offset`
/// back.
#[derive(Clone, Copy, Debug)]
pub(super) struct Seq {
    pub(super) lit_len: u32,
    pub(super) offset: u32,
    pub(super) match_len: u32,
}

/// One meta-block's sequences. Its literals are the input between them.
#[derive(Default)]
pub(super) struct SeqStore {
    pub(super) seqs: Vec<Seq>,
}

impl SeqStore {
    pub(super) fn clear(&mut self) {
        self.seqs.clear();
    }

    /// Adds the literals from `anchor` and a match at `start`.
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // within a meta-block
    pub(super) fn push(&mut self, anchor: usize, start: usize, offset: usize, len: usize) {
        self.seqs.push(Seq {
            lit_len: (start - anchor) as u32,
            offset: offset as u32,
            match_len: len as u32,
        });
    }
}

/// Bytes a match finder reads past a position it hashes.
pub(super) const HASH_READ: usize = 8;

#[inline]
pub(super) fn load_u32(data: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&data[at..at + 4]);
    u32::from_le_bytes(word)
}

#[inline]
pub(super) fn load_u64(data: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&data[at..at + 8]);
    u64::from_le_bytes(word)
}

/// Multiplicative hash of the low `len` bytes of `word` to `bits` bits,
/// with libzstd's primes.
#[inline]
#[allow(clippy::cast_possible_truncation)] // < 2^bits
pub(super) const fn hash(word: u64, len: u32, bits: u32) -> usize {
    if len == 4 {
        return ((word as u32).wrapping_mul(2_654_435_761) >> (32 - bits)) as usize;
    }
    let prime: u64 = match len {
        5 => 889_523_592_379,
        6 => 227_718_039_650_203,
        7 => 58_295_818_150_454_627,
        _ => 0xCF1B_BCDC_B7A5_6463,
    };
    ((word << (64 - 8 * len)).wrapping_mul(prime) >> (64 - bits)) as usize
}

/// Length of the common prefix of `data[a..]` and `data[b..]`, up to `max`.
#[inline]
pub(super) fn common_len(data: &[u8], a: usize, b: usize, max: usize) -> usize {
    let (x, x_tail) = data[a..a + max].as_chunks::<8>();
    let (y, y_tail) = data[b..b + max].as_chunks::<8>();
    for (i, (x, y)) in x.iter().zip(y).enumerate() {
        let diff = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if diff != 0 {
            return i * 8 + (diff.trailing_zeros() / 8) as usize;
        }
    }
    x.len() * 8
        + x_tail
            .iter()
            .zip(y_tail)
            .take_while(|(x, y)| x == y)
            .count()
}

/// Whether a match of `len` bytes `dist` back is likely to cost fewer
/// bits than its literals: the C library's backward reference score, 135
/// per byte against 30 per bit of distance, above its minimum.
pub(super) const fn pays(len: usize, dist: usize) -> bool {
    135 * len >= 100 + 30 * dist.ilog2() as usize
}

/// A table of positions, zeroed.
pub(super) fn table(bits: u32) -> Box<[u32]> {
    vec![0; 1 << bits].into_boxed_slice()
}

/// Moves the positions in `table` `by` back, as the data they index does.
/// Positions that fall off the front become 0.
pub(super) fn shift(table: &mut [u32], by: u32) {
    for entry in table {
        *entry = entry.saturating_sub(by);
    }
}

/// The match finder a level uses.
pub(super) enum Matcher {
    Fast(super::fast::Fast),
    Double(super::fast::Double),
    Row(Box<super::lazy::Row>),
}

impl Matcher {
    pub(super) fn reset(&mut self) {
        match self {
            Self::Fast(m) => m.reset(),
            Self::Double(m) => m.reset(),
            Self::Row(m) => m.reset(),
        }
    }

    /// Moves every position `by` back, as the data they index does.
    pub(super) fn shift(&mut self, by: u32) {
        match self {
            Self::Fast(m) => m.shift(by),
            Self::Double(m) => m.shift(by),
            Self::Row(m) => m.shift(by),
        }
    }

    /// Finds the sequences of `data[start..end]` into `store`, matching
    /// as far as `window` back.
    pub(super) fn find(
        &mut self,
        data: &[u8],
        start: usize,
        end: usize,
        window: usize,
        store: &mut SeqStore,
    ) {
        store.clear();
        match self {
            Self::Fast(m) => m.find(data, start, end, window, store),
            Self::Double(m) => m.find(data, start, end, window, store),
            Self::Row(m) => m.find(data, start, end, window, store),
        }
    }
}
