//! Brotli decoding.
//!
//! [`Decompressor`] decodes whole buffers straight into the output, which
//! is the stream's history. [`DecompressStream`] decodes into a window it
//! keeps, and hands that out in pieces.

mod bitreader;
mod commands;
mod header;
mod huffman;
mod stream;

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::Error;
use bitreader::BitReader;
use commands::{Output as Target, State, Stop, WILD};
use header::{MetaBlock, MetaHeader, read_meta_header, read_window};
pub use stream::DecompressStream;

/// Where whole-buffer decoding writes: a caller's slice, or a `Vec` that
/// grows.
trait Output {
    fn buf(&mut self) -> &mut [u8];
    /// Makes `buf` at least `len` long, if it can grow.
    fn reserve(&mut self, len: usize);
}

impl Output for &mut [u8] {
    fn buf(&mut self) -> &mut [u8] {
        self
    }

    fn reserve(&mut self, _: usize) {}
}

impl Output for Vec<u8> {
    fn buf(&mut self) -> &mut [u8] {
        self
    }

    fn reserve(&mut self, len: usize) {
        if self.len() < len {
            let len = len.max(self.len().saturating_mul(2));
            self.resize(len, 0);
        }
    }
}

/// A reusable Brotli decoder.
///
/// Holds the decode tables and context maps of a meta-block (a few KiB for
/// typical streams), so one decoder can be kept and reused instead of
/// allocating per stream.
///
/// # Example
///
/// ```rust
/// use brotli_turbo::{Decompressor, Level, compress};
///
/// let compressed = compress(b"turbo turbo turbo", Level::DEFAULT);
/// let mut decompressor = Decompressor::new();
/// assert_eq!(decompressor.decompress(&compressed).unwrap(), b"turbo turbo turbo");
/// ```
pub struct Decompressor {
    meta: Box<MetaBlock>,
}

impl core::fmt::Debug for Decompressor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Decompressor").finish_non_exhaustive()
    }
}

impl Default for Decompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl Decompressor {
    /// Creates a decoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            meta: Box::default(),
        }
    }

    /// Decompresses a Brotli stream into a new `Vec`.
    ///
    /// The output grows as needed, and a meta-block of a few bytes can
    /// expand to 16 MiB whatever its compressed size. Use
    /// [`decompress_into`](Self::decompress_into) to cap it.
    ///
    /// # Errors
    ///
    /// Any [`Error`] except [`Error::BufferTooSmall`] if `input` isn't a
    /// valid stream with nothing after it.
    pub fn decompress(&mut self, input: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        let len = self.decode(input, &mut out)?;
        out.truncate(len);
        Ok(out)
    }

    /// Decompresses a Brotli stream into `out`, returning the number of
    /// bytes written. Bytes of `out` past that are unspecified.
    ///
    /// # Errors
    ///
    /// [`Error::BufferTooSmall`] if the output doesn't fit in `out`, or any
    /// other [`Error`] as for [`decompress`](Self::decompress).
    pub fn decompress_into(&mut self, input: &[u8], mut out: &mut [u8]) -> Result<usize, Error> {
        self.decode(input, &mut out)
    }

    fn decode(&mut self, input: &[u8], out: &mut impl Output) -> Result<usize, Error> {
        let mut br = BitReader::new(input);
        let window = read_window(&mut br)?;
        let mut st = State::new();
        let mut pos = 0;
        loop {
            let header = read_meta_header(&mut br)?;
            if br.overflowed() {
                return Err(Error::UnexpectedEof);
            }
            let (len, last) = match header {
                MetaHeader::LastEmpty => break,
                MetaHeader::Metadata { len, last } => {
                    skip_bytes(&mut br, len)?;
                    if last {
                        break;
                    }
                    continue;
                }
                MetaHeader::Uncompressed { len } => {
                    let bytes = skip_bytes(&mut br, len)?;
                    out.reserve(pos + len);
                    let dst = out
                        .buf()
                        .get_mut(pos..pos + len)
                        .ok_or(Error::BufferTooSmall)?;
                    dst.copy_from_slice(bytes);
                    pos += len;
                    continue;
                }
                MetaHeader::Compressed { len, last } => (len, last),
            };

            st.blocks = self.meta.read(&mut br)?;
            if br.overflowed() {
                return Err(Error::UnexpectedEof);
            }
            out.reserve(pos + len + WILD);
            let dst = out.buf();
            if pos + len > dst.len() {
                return Err(Error::BufferTooSmall);
            }
            let mut target = Target {
                dst,
                pos,
                end: pos + len,
                before: 0,
                window,
                pause: usize::MAX,
            };
            match self.meta.run(&mut st, &mut br, &mut target)? {
                Stop::Done => pos = target.end,
                Stop::NeedInput | Stop::Pause => return Err(Error::UnexpectedEof),
            }
            if last {
                break;
            }
        }
        if !br.align() {
            return Err(Error::InvalidHeader);
        }
        if br.overflowed() {
            return Err(Error::UnexpectedEof);
        }
        if br.byte_pos() != input.len() {
            return Err(Error::TrailingData);
        }
        Ok(pos)
    }
}

/// Skips to the next byte boundary and past `len` bytes, which it returns.
fn skip_bytes<'a>(br: &mut BitReader<'a>, len: usize) -> Result<&'a [u8], Error> {
    if !br.align() {
        return Err(Error::InvalidHeader);
    }
    let start = br.byte_pos();
    let bytes = br
        .input()
        .get(start..start.saturating_add(len))
        .ok_or(Error::UnexpectedEof)?;
    br.seek(start + len);
    Ok(bytes)
}
