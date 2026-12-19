//! LSB-first bit input.

/// Bytes past the next load that [`BitReader::has_margin`] asks for: more
/// than a command, a literal or a distance reads, refills included.
const MARGIN: usize = 32;

/// `(1 << n) - 1` for `n` < 64.
#[inline]
pub(super) const fn mask(n: u32) -> u64 {
    (1 << (n & 63)) - 1
}

/// Reads a slice LSB first through a 64-bit buffer, refilled with whole
/// words. Past the end of the slice it reads zeros, and
/// [`overflowed`](Self::overflowed) tells.
#[derive(Clone)]
pub(super) struct BitReader<'a> {
    src: &'a [u8],
    /// The bytes not loaded yet.
    rest: &'a [u8],
    /// Zero bytes loaded past the end of `src`.
    over: usize,
    buf: u64,
    /// Bits in `buf`. Bits above them are the stream's next bits or zero.
    bits: u32,
}

impl<'a> BitReader<'a> {
    pub(super) fn new(src: &'a [u8]) -> Self {
        let mut br = Self {
            src,
            rest: src,
            over: 0,
            buf: 0,
            bits: 0,
        };
        br.refill();
        br
    }

    /// Buffers at least 56 bits.
    #[inline]
    pub(super) fn refill(&mut self) {
        if let Some(word) = self.rest.first_chunk::<8>() {
            self.buf |= u64::from_le_bytes(*word) << self.bits;
            // At most 7: the mask only tells the compiler so.
            let n = (63 - self.bits as usize) >> 3 & 7;
            self.rest = &self.rest[n..];
            self.bits |= 0b11_1000;
        } else {
            self.refill_tail();
        }
    }

    #[cold]
    fn refill_tail(&mut self) {
        while self.bits < 56 {
            if let Some((&byte, rest)) = self.rest.split_first() {
                self.buf |= u64::from(byte) << self.bits;
                self.rest = rest;
            } else {
                self.over += 1;
            }
            self.bits += 8;
        }
    }

    /// How many bits are buffered.
    #[inline]
    pub(super) const fn available(&self) -> u32 {
        self.bits
    }

    /// The buffered bits, at least 56 after a refill.
    #[inline]
    pub(super) const fn peek(&self) -> u64 {
        self.buf
    }

    #[inline]
    pub(super) const fn consume(&mut self, n: u32) {
        self.buf >>= n;
        self.bits -= n;
    }

    /// The next `n` bits, of those buffered.
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // n <= 32
    pub(super) const fn bits(&mut self, n: u32) -> u32 {
        let value = (self.buf & mask(n)) as u32;
        self.consume(n);
        value
    }

    /// Whether a whole command, literal or distance can be read without
    /// reaching the end of the input.
    #[inline]
    pub(super) const fn has_margin(&self) -> bool {
        self.rest.len() >= MARGIN
    }

    /// Bits read so far.
    pub(super) const fn position(&self) -> usize {
        (self.src.len() - self.rest.len() + self.over) * 8 - self.bits as usize
    }

    /// The input, all of it.
    pub(super) const fn input(&self) -> &'a [u8] {
        self.src
    }

    /// Skips the first `n` < 8 bits.
    pub(super) fn skip(&mut self, n: u32) {
        self.consume(n);
        self.refill();
    }

    /// Whether more bits were read than the input has.
    pub(super) const fn overflowed(&self) -> bool {
        self.position() > self.src.len() * 8
    }

    /// Skips to the next byte boundary. Returns whether the skipped bits
    /// were zeros, as they must be.
    pub(super) fn align(&mut self) -> bool {
        let n = self.bits % 8;
        self.refill();
        self.bits(n) == 0
    }

    /// The byte after the last bit read, past the input if it overflowed.
    pub(super) const fn byte_pos(&self) -> usize {
        self.position().div_ceil(8)
    }

    /// Continues reading at byte `pos`.
    pub(super) fn seek(&mut self, pos: usize) {
        self.rest = self.src.get(pos..).unwrap_or_default();
        self.over = pos.saturating_sub(self.src.len());
        self.buf = 0;
        self.bits = 0;
        self.refill();
    }
}
