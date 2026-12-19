//! Streaming encoding.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::bitwriter::BitWriter;
use super::lz::{Matcher, SeqStore};
use super::metablock::MetaEncoder;
use super::{Level, META_LEN, Params, write_window};
use crate::stream::{Flush, Status, StreamResult};
use crate::tables::INITIAL_DISTANCES;

/// A Brotli encoder that takes its input and gives its output in pieces of
/// any size, as the C library's `BrotliEncoderCompressStream` does.
///
/// Input is buffered until a whole meta-block's worth is in, unless a
/// [`Flush`] asks for it sooner. It keeps the level's match finder tables,
/// and up to twice its 4 MiB window of input as history.
///
/// # Example
///
/// ```rust
/// use brotli_turbo::{decompress, CompressStream, Flush, Level, Status};
///
/// let data = b"one piece at a time, one piece at a time".repeat(100);
/// let mut stream = CompressStream::new(Level::DEFAULT);
/// let mut compressed = Vec::new();
/// let mut chunk = [0u8; 64];
/// for piece in data.chunks(1000) {
///     let mut piece = piece;
///     while !piece.is_empty() {
///         let r = stream.compress(piece, &mut chunk, Flush::None);
///         compressed.extend_from_slice(&chunk[..r.written]);
///         piece = &piece[r.consumed..];
///     }
/// }
/// loop {
///     let r = stream.compress(&[], &mut chunk, Flush::Finish);
///     compressed.extend_from_slice(&chunk[..r.written]);
///     if r.status == Status::StreamEnd {
///         break;
///     }
/// }
/// assert_eq!(decompress(&compressed).unwrap(), data);
/// ```
pub struct CompressStream {
    level: Level,
    params: Params,
    matcher: Matcher,
    meta: Box<MetaEncoder>,
    store: SeqStore,
    dists: [u32; 4],
    /// History, then input not yet encoded from `start`.
    buf: Vec<u8>,
    start: usize,
    /// The stream so far, handed out up to `out_pos`.
    w: BitWriter,
    out_pos: usize,
    finished: bool,
}

impl core::fmt::Debug for CompressStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CompressStream")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

impl CompressStream {
    /// Creates an encoder at `level`.
    #[must_use]
    pub fn new(level: Level) -> Self {
        let params = Params::new(level, None);
        let mut stream = Self {
            level,
            params,
            matcher: params.matcher(),
            meta: Box::new(MetaEncoder::new(params.modeling())),
            store: SeqStore::default(),
            dists: INITIAL_DISTANCES,
            buf: Vec::new(),
            start: 0,
            w: BitWriter::default(),
            out_pos: 0,
            finished: false,
        };
        stream.reset();
        stream
    }

    /// The level this encoder compresses at.
    #[must_use]
    pub const fn level(&self) -> Level {
        self.level
    }

    /// Starts over on a new stream, keeping the allocations.
    pub fn reset(&mut self) {
        self.matcher.reset();
        self.dists = INITIAL_DISTANCES;
        self.buf.clear();
        self.start = 0;
        self.w.clear();
        write_window(&mut self.w, self.params.window_log);
        self.out_pos = 0;
        self.finished = false;
    }

    /// Compresses from `input` into `output`, as far as either goes.
    ///
    /// With [`Flush::None`], it may take input without writing anything.
    /// With any other `flush`, call again (with the rest of the input, or
    /// none) until it returns with room to spare in `output`: then all the
    /// input passed is put out. [`Flush::Finish`] ends the stream; it
    /// returns [`Status::StreamEnd`] once all of it is written, and takes
    /// no more input until [`reset`](Self::reset).
    pub fn compress(&mut self, input: &[u8], output: &mut [u8], flush: Flush) -> StreamResult {
        let mut consumed = 0;
        let mut written = 0;
        let status = loop {
            let ready = self.w.bytes();
            let n = (ready.len() - self.out_pos).min(output.len() - written);
            output[written..written + n].copy_from_slice(&ready[self.out_pos..self.out_pos + n]);
            self.out_pos += n;
            written += n;
            if self.out_pos < ready.len() {
                break Status::Ok;
            }
            self.w.drain(self.out_pos);
            self.out_pos = 0;
            if self.finished {
                break Status::StreamEnd;
            }

            consumed += self.take(&input[consumed..]);
            let pending = self.buf.len() - self.start;
            let more = consumed < input.len();
            if pending == META_LEN && (more || flush != Flush::Finish) {
                self.write_meta(false);
                continue;
            }
            match flush {
                Flush::None => break Status::Ok,
                Flush::Block if pending == 0 && self.w.is_flushed() => break Status::Ok,
                Flush::Block => {
                    if pending > 0 {
                        self.write_meta(false);
                    }
                    // An empty metadata meta-block, which ends at a byte boundary.
                    self.w.write(0b00_0110, 6);
                    self.w.align();
                }
                Flush::Finish => {
                    if pending == 0 {
                        self.w.write(3, 2);
                    } else {
                        self.write_meta(true);
                    }
                    self.w.align();
                    self.finished = true;
                }
            }
        };
        StreamResult {
            consumed,
            written,
            status,
        }
    }

    /// Buffers what of `input` fits in the meta-block being filled. Returns
    /// how much it took.
    fn take(&mut self, input: &[u8]) -> usize {
        if self.finished {
            return 0;
        }
        let window = 1 << self.params.window_log;
        if self.start >= 2 * window {
            // Keep at least a window of history.
            let drop = (self.start - window) & !(window - 1);
            self.buf.drain(..drop);
            self.start -= drop;
            #[allow(clippy::cast_possible_truncation)] // < 2^31
            self.matcher.shift(drop as u32);
        }
        let n = input.len().min(META_LEN - (self.buf.len() - self.start));
        self.buf.extend_from_slice(&input[..n]);
        n
    }

    /// Encodes the buffered input as a meta-block.
    fn write_meta(&mut self, last: bool) {
        let end = self.buf.len();
        self.matcher.find(
            &self.buf,
            self.start,
            end,
            self.params.window(),
            &mut self.store,
        );
        self.meta.write(
            &self.buf[..end],
            self.start,
            &self.store.seqs,
            last,
            &mut self.dists,
            &mut self.w,
        );
        self.start = end;
    }
}
