//! Brotli encoding.

mod bitwriter;
mod context;
mod fast;
mod huffman;
mod lazy;
mod lz;
mod metablock;
mod stream;

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::Error;
use crate::tables::INITIAL_DISTANCES;
use bitwriter::BitWriter;
use lz::{Matcher, SeqStore};
use metablock::{MetaEncoder, Modeling};
pub use stream::CompressStream;

/// Input per meta-block, at most.
const META_LEN: usize = 1 << 18;
/// Largest window: 4 MiB, the C library's default.
const MAX_WINDOW_LOG: u32 = 22;

/// A compression level, from 1 (fastest) to 9.
///
/// Levels 1 to 3 use one hash table, 4 two, and 5 to 9 hash chains searched
/// deeper and with more lookahead as the level rises: libzstd's match
/// finders, by way of zstd-turbo. Literals are coded by their context, the
/// two bytes before them. Up to level 5 the context mode and the contexts
/// that share a prefix code are chosen from a sample of the input; from
/// level 6, from all of its literals. The levels don't match the C
/// library's qualities one for one.
///
/// # Example
///
/// ```rust
/// use brotli_turbo::Level;
///
/// assert_eq!(Level::new(9), Some(Level::BEST));
/// assert_eq!(Level::new(10), None);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Level(u8);

impl Level {
    /// Level 1.
    pub const FASTEST: Self = Self(1);
    /// Level 5.
    pub const DEFAULT: Self = Self(5);
    /// Level 9.
    pub const BEST: Self = Self(9);

    /// The level `level`, or `None` outside 1 to 9.
    #[must_use]
    pub const fn new(level: u8) -> Option<Self> {
        if matches!(level, 1..=9) {
            Some(Self(level))
        } else {
            None
        }
    }

    /// The level as a number from 1 to 9.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for Level {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Strategy {
    Fast,
    Double,
    Greedy,
    Lazy,
    Lazy2,
}

/// A level's parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Params {
    window_log: u32,
    chain_log: u32,
    hash_log: u32,
    search_log: u32,
    min_match: u32,
    strategy: Strategy,
}

/// Chain, hash and search logs, minimum match and strategy: libzstd's
/// parameters of the same level.
const PARAMS: [(u8, u8, u8, u8, Strategy); 9] = [
    (13, 14, 1, 7, Strategy::Fast),
    (15, 15, 1, 7, Strategy::Fast),
    (16, 16, 1, 7, Strategy::Fast),
    (18, 18, 1, 6, Strategy::Double),
    (18, 19, 3, 5, Strategy::Greedy),
    (18, 19, 3, 5, Strategy::Lazy),
    (19, 20, 4, 5, Strategy::Lazy),
    (19, 20, 4, 5, Strategy::Lazy2),
    (20, 21, 4, 5, Strategy::Lazy2),
];

impl Params {
    /// The parameters for `level`, shrunk to fit an input of `size` bytes
    /// if it's known.
    fn new(level: Level, size: Option<usize>) -> Self {
        let (chain_log, hash_log, search_log, min_match, strategy) =
            PARAMS[usize::from(level.0 - 1)];
        let mut p = Self {
            window_log: MAX_WINDOW_LOG,
            chain_log: u32::from(chain_log),
            hash_log: u32::from(hash_log),
            search_log: u32::from(search_log),
            min_match: u32::from(min_match),
            strategy,
        };
        if let Some(size) = size {
            // The window is 16 bytes short of its power of two.
            let size_log = usize::BITS - (size + 15).leading_zeros();
            p.window_log = p.window_log.min(size_log.max(10));
            p.hash_log = p.hash_log.min(p.window_log + 1);
            p.chain_log = p.chain_log.min(p.window_log);
        }
        p
    }

    fn matcher(self) -> Matcher {
        let lazy = match self.strategy {
            Strategy::Fast => return Matcher::Fast(fast::Fast::new(self.hash_log, self.min_match)),
            Strategy::Double => {
                return Matcher::Double(fast::Double::new(
                    self.hash_log,
                    self.chain_log,
                    self.min_match,
                ));
            }
            Strategy::Greedy => 0,
            Strategy::Lazy => 1,
            Strategy::Lazy2 => 2,
        };
        Matcher::Row(Box::new(lazy::Row::new(
            self.hash_log,
            self.search_log,
            self.min_match,
            lazy,
        )))
    }

    /// The farthest a match may reach.
    const fn window(self) -> usize {
        (1 << self.window_log) - 16
    }

    const fn modeling(self) -> Modeling {
        match self.strategy {
            Strategy::Fast | Strategy::Double | Strategy::Greedy => Modeling::Sampled,
            _ => Modeling::Full,
        }
    }
}

/// The most bytes compressing `len` bytes can produce, at any level.
///
/// A meta-block that doesn't shrink is stored uncompressed, so output
/// exceeds the input only by the stream and meta-block headers.
#[must_use]
pub const fn compress_bound(len: usize) -> usize {
    let blocks = if len == 0 { 1 } else { len.div_ceil(META_LEN) };
    len + 5 * blocks + 2
}

/// Writes the stream header: the window's log (RFC 7932 §9.1).
fn write_window(w: &mut BitWriter, window_log: u32) {
    let window_log = u64::from(window_log);
    match window_log {
        16 => w.write(0, 1),
        17 => w.write(1, 7),
        18.. => w.write(((window_log - 17) << 1) | 1, 4),
        _ => w.write(((window_log - 8) << 4) | 1, 7),
    }
}

/// A reusable Brotli encoder.
///
/// Holds the match finder's tables (up to 10 MiB at level 9, less for
/// small inputs) and the meta-block buffers, so one compressor can be kept
/// and reused instead of allocating per input.
///
/// # Example
///
/// ```rust
/// use brotli_turbo::{Compressor, Level, decompress};
///
/// let mut compressor = Compressor::new(Level::FASTEST);
/// let compressed = compressor.compress(b"turbo turbo turbo");
/// assert_eq!(decompress(&compressed).unwrap(), b"turbo turbo turbo");
/// ```
pub struct Compressor {
    level: Level,
    matcher: Option<(Params, Matcher)>,
    meta: Box<MetaEncoder>,
    store: SeqStore,
    scratch: Vec<u8>,
}

impl core::fmt::Debug for Compressor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Compressor")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

impl Compressor {
    /// Creates an encoder for `level`.
    #[must_use]
    pub fn new(level: Level) -> Self {
        Self {
            level,
            matcher: None,
            meta: Box::new(MetaEncoder::new(Params::new(level, None).modeling())),
            store: SeqStore::default(),
            scratch: Vec::new(),
        }
    }

    /// Compresses `input` as one Brotli stream into a new `Vec`.
    #[must_use]
    pub fn compress(&mut self, input: &[u8]) -> Vec<u8> {
        self.compress_to(input, Vec::with_capacity(input.len() / 4 + 64))
    }

    /// Compresses `input` as one Brotli stream into `out`, returning the
    /// number of bytes written. A buffer of
    /// [`compress_bound(input.len())`](compress_bound) bytes always fits.
    ///
    /// # Errors
    ///
    /// [`Error::BufferTooSmall`] if the stream doesn't fit in `out`.
    pub fn compress_into(&mut self, input: &[u8], out: &mut [u8]) -> Result<usize, Error> {
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.clear();
        let stream = self.compress_to(input, scratch);
        let len = stream.len();
        let fits = out.get_mut(..len).map(|dst| dst.copy_from_slice(&stream));
        self.scratch = stream;
        fits.map(|()| len).ok_or(Error::BufferTooSmall)
    }

    fn compress_to(&mut self, input: &[u8], out: Vec<u8>) -> Vec<u8> {
        let params = Params::new(self.level, Some(input.len()));
        let window = params.window();
        let mut w = BitWriter::new(out);
        write_window(&mut w, params.window_log);
        if input.is_empty() {
            w.write(3, 2);
            return w.finish();
        }
        let matcher = match &mut self.matcher {
            Some((p, m)) if *p == params => {
                m.reset();
                m
            }
            slot => &mut slot.insert((params, params.matcher())).1,
        };

        let mut dists = INITIAL_DISTANCES;
        // Positions are kept relative to `base`, moved up as they near 2^32.
        let mut base = 0;
        let mut pos = 0;
        while pos < input.len() {
            let end = (pos + META_LEN).min(input.len());
            if end - base > 1 << 31 {
                let by = (pos - base - (1 << params.window_log)) & !((1 << params.window_log) - 1);
                #[allow(clippy::cast_possible_truncation)] // < 2^31
                matcher.shift(by as u32);
                base += by;
            }
            matcher.find(
                &input[base..],
                pos - base,
                end - base,
                window,
                &mut self.store,
            );
            self.meta.write(
                &input[base..end],
                pos - base,
                &self.store.seqs,
                end == input.len(),
                &mut dists,
                &mut w,
            );
            pos = end;
        }
        w.finish()
    }
}
