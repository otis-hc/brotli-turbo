//! LSB-first bit output.

use alloc::vec::Vec;

/// Bytes the buffer keeps past the written ones, so a flush can store a
/// whole word unchecked by growth.
const SLACK: usize = 8;

/// Writes bits LSB first onto the end of a buffer it owns.
///
/// Bits gather in a 64-bit accumulator; a flush stores all of it and keeps
/// the bits of the last partial byte. [`put`](Self::put) adds bits without
/// flushing, so several can share one [`flush`](Self::flush).
#[derive(Default)]
pub(super) struct BitWriter {
    /// The bytes written, then at least [`SLACK`] more once anything is.
    out: Vec<u8>,
    /// Bytes written.
    len: usize,
    acc: u64,
    bits: u32,
}

/// A position to [`rewind`](BitWriter::rewind) to.
#[derive(Clone, Copy)]
pub(super) struct Mark {
    len: usize,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    pub(super) fn new(mut out: Vec<u8>) -> Self {
        let len = out.len();
        out.resize(len + SLACK, 0);
        Self {
            out,
            len,
            acc: 0,
            bits: 0,
        }
    }

    /// Adds the low `n` bits of `value`, which has no bits above them,
    /// without flushing: at most 63 bits may be pending.
    #[inline]
    pub(super) const fn put(&mut self, value: u64, n: u32) {
        debug_assert!(n <= 56 && value >> n == 0 && self.bits + n <= 63);
        self.acc |= value << self.bits;
        self.bits += n;
    }

    /// Moves the whole bytes pending to the buffer, leaving at most 7 bits.
    #[inline]
    pub(super) fn flush(&mut self) {
        if self.out.len() < self.len + SLACK {
            self.grow();
        }
        if let Some(word) = self.out.get_mut(self.len..self.len + SLACK) {
            word.copy_from_slice(&self.acc.to_le_bytes());
        }
        let bytes = self.bits >> 3;
        self.len += bytes as usize;
        self.acc >>= bytes * 8;
        self.bits &= 7;
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let len = (self.len + SLACK).max(2 * self.out.len());
        self.out.resize(len, 0);
    }

    /// Makes room for `bytes` more bytes, so flushes before then don't grow
    /// the buffer.
    pub(super) fn reserve(&mut self, bytes: usize) {
        let len = self.len + bytes + SLACK;
        if self.out.len() < len {
            self.out.resize(len, 0);
        }
    }

    /// A writer of at most `bytes` more bytes, whose state stays in
    /// registers: it never grows the buffer. [`end`](Self::end) takes its
    /// bits back.
    pub(super) fn fixed(&mut self, bytes: usize) -> FixedWriter<'_> {
        self.reserve(bytes);
        let end = self.len + bytes + SLACK;
        FixedWriter {
            out: &mut self.out[self.len..end],
            end,
            acc: self.acc,
            bits: self.bits,
        }
    }

    /// Takes back what `fixed`'s writer wrote.
    pub(super) const fn end(&mut self, (pos, acc, bits): (usize, u64, u32)) {
        self.len = pos;
        self.acc = acc;
        self.bits = bits;
    }

    /// Writes the low `n` <= 56 bits of `value`, which has no bits above
    /// them.
    #[inline]
    pub(super) fn write(&mut self, value: u64, n: u32) {
        self.put(value, n);
        self.flush();
    }

    /// Starts over, keeping the buffer's allocation.
    pub(super) const fn clear(&mut self) {
        self.len = 0;
        self.acc = 0;
        self.bits = 0;
    }

    /// Whether every bit written is in [`bytes`](Self::bytes).
    pub(super) const fn is_flushed(&self) -> bool {
        self.bits == 0
    }

    /// Bits written so far.
    pub(super) const fn bit_len(&self) -> usize {
        self.len * 8 + self.bits as usize
    }

    pub(super) const fn mark(&self) -> Mark {
        Mark {
            len: self.len,
            acc: self.acc,
            bits: self.bits,
        }
    }

    /// Forgets everything written since `mark`.
    pub(super) const fn rewind(&mut self, mark: Mark) {
        self.len = mark.len;
        self.acc = mark.acc;
        self.bits = mark.bits;
    }

    /// Pads with zeros to a byte boundary, and moves the whole bytes to the
    /// buffer.
    pub(super) fn align(&mut self) {
        self.bits = self.bits.next_multiple_of(8);
        self.flush();
    }

    /// Writes `bytes` after an [`align`](Self::align).
    pub(super) fn write_bytes(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.bits, 0);
        self.reserve(bytes.len());
        self.out[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    /// The whole bytes written: all of them after an [`align`](Self::align).
    pub(super) fn bytes(&self) -> &[u8] {
        &self.out[..self.len]
    }

    /// Drops the first `n` whole bytes, which have been handed out.
    pub(super) fn drain(&mut self, n: usize) {
        self.out.drain(..n);
        self.len -= n;
    }

    /// Pads to a byte boundary and returns the buffer.
    pub(super) fn finish(mut self) -> Vec<u8> {
        self.align();
        self.out.truncate(self.len);
        self.out
    }
}

/// A [`BitWriter`] borrowed for a known number of bytes.
pub(super) struct FixedWriter<'a> {
    /// The bytes from the next one to write on.
    out: &'a mut [u8],
    /// Where `out` ends in the stream.
    end: usize,
    acc: u64,
    bits: u32,
}

impl FixedWriter<'_> {
    /// As [`BitWriter::put`].
    #[inline]
    pub(super) const fn put(&mut self, value: u64, n: u32) {
        debug_assert!(n <= 56 && value >> n == 0 && self.bits + n <= 63);
        self.acc |= value << self.bits;
        self.bits += n;
    }

    /// As [`BitWriter::flush`]. Panics past the bytes it was made for.
    #[inline]
    pub(super) fn flush(&mut self) {
        let out = core::mem::take(&mut self.out);
        out[..SLACK].copy_from_slice(&self.acc.to_le_bytes());
        let bytes = self.bits >> 3 & 7;
        self.out = &mut out[bytes as usize..];
        self.acc >>= bytes * 8;
        self.bits &= 7;
    }

    /// Its state, for [`BitWriter::end`].
    pub(super) const fn state(&self) -> (usize, u64, u32) {
        (self.end - self.out.len(), self.acc, self.bits)
    }
}
