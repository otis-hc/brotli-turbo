//! Streaming decoding.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::bitreader::BitReader;
use super::commands::{Output, State, Stop, WILD};
use super::header::{MetaBlock, MetaHeader, read_meta_header, read_window};
use crate::Error;
use crate::stream::{Status, StreamResult};

/// Input taken at a time, at least: more if a step needs more.
const CHUNK: usize = 1 << 16;
/// Output decoded at a time before it's handed out.
const PAUSE: usize = 1 << 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Header,
    MetaHeader,
    Commands {
        end: usize,
        last: bool,
    },
    Copy {
        left: usize,
    },
    Skip {
        left: usize,
        last: bool,
    },
    /// After the last meta-block: the padding to the byte boundary.
    Finish,
    End,
}

/// A Brotli decoder that takes its input and gives its output in pieces of
/// any size, as the C library's `BrotliDecoderDecompressStream` does.
///
/// Each [`decompress`](Self::decompress) call uses as much input and fills
/// as much output as it can. Input it can't finish a step with (a
/// meta-block header, or one command) is held, so it's never asked for
/// twice; [`StreamResult::consumed`] counts it.
///
/// It keeps up to about twice the stream's window of output, plus a
/// meta-block (the window is at most 16 MiB, 4 MiB at the levels of this
/// crate). On untrusted input, bound the total output yourself: a
/// meta-block of a few bytes can expand to 16 MiB.
///
/// # Example
///
/// ```rust
/// use brotli_turbo::{compress, DecompressStream, Level};
///
/// let data = b"one piece at a time, one piece at a time".repeat(100);
/// let compressed = compress(&data, Level::DEFAULT);
///
/// let mut stream = DecompressStream::new();
/// let mut out = Vec::new();
/// let mut chunk = [0u8; 64];
/// for piece in compressed.chunks(7) {
///     let mut piece = piece;
///     loop {
///         let r = stream.decompress(piece, &mut chunk).unwrap();
///         out.extend_from_slice(&chunk[..r.written]);
///         piece = &piece[r.consumed..];
///         if piece.is_empty() && r.written < chunk.len() {
///             break;
///         }
///     }
/// }
/// assert_eq!(out, data);
/// ```
pub struct DecompressStream {
    meta: Box<MetaBlock>,
    state: State,
    stage: Stage,
    window: usize,
    /// Input not yet decoded: `held[start..]`, from bit `bit` of its first
    /// byte.
    held: Vec<u8>,
    start: usize,
    bit: u32,
    /// Held bytes the stage needs before it's tried again: one more than
    /// it failed with.
    need: usize,
    out: Decoded,
}

/// `buf[..pos]` is decoded output, handed out up to `out_pos`; the stream
/// had `before` bytes before it.
#[derive(Default)]
struct Decoded {
    buf: Vec<u8>,
    pos: usize,
    out_pos: usize,
    before: usize,
}

impl Decoded {
    /// Makes room for `len` bytes after `pos`, first dropping output
    /// `window` no longer reaches if that frees at least as much as it
    /// keeps. All output so far has been handed out.
    fn make_room(&mut self, len: usize, window: usize) {
        let keep = self.pos.min(window);
        let from = self.pos - keep;
        if from > 0 && from >= keep {
            self.buf.copy_within(from..self.pos, 0);
            self.before = self.before.saturating_add(from);
            self.pos = keep;
            self.out_pos = keep;
        }
        let need = self.pos + len + WILD;
        if need > self.buf.len() {
            self.buf.resize(need, 0);
        }
    }
}

impl core::fmt::Debug for DecompressStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DecompressStream").finish_non_exhaustive()
    }
}

impl Default for DecompressStream {
    fn default() -> Self {
        Self::new()
    }
}

impl DecompressStream {
    /// Creates a decoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            meta: Box::default(),
            state: State::new(),
            stage: Stage::Header,
            window: 0,
            held: Vec::new(),
            start: 0,
            bit: 0,
            need: 0,
            out: Decoded::default(),
        }
    }

    /// Starts over on a new stream, keeping the allocations.
    pub fn reset(&mut self) {
        self.state = State::new();
        self.stage = Stage::Header;
        self.held.clear();
        self.start = 0;
        self.bit = 0;
        self.need = 0;
        self.out.pos = 0;
        self.out.out_pos = 0;
        self.out.before = 0;
    }

    /// Decodes from `input` into `output`, as far as either goes.
    ///
    /// Returns [`Status::StreamEnd`] once the stream is complete and
    /// written out. Until then, call again with the rest of the input (the
    /// bytes past `consumed`) and more of it, or with more output room. An
    /// input that ends before [`Status::StreamEnd`] is truncated.
    ///
    /// # Errors
    ///
    /// Any [`Error`] but [`Error::BufferTooSmall`] and
    /// [`Error::UnexpectedEof`], if the stream is invalid. The decoder must
    /// then be [`reset`](Self::reset) before it's used again.
    pub fn decompress(&mut self, input: &[u8], output: &mut [u8]) -> Result<StreamResult, Error> {
        let mut consumed = 0;
        let mut written = 0;
        loop {
            let out = &mut self.out;
            let n = (out.pos - out.out_pos).min(output.len() - written);
            output[written..written + n].copy_from_slice(&out.buf[out.out_pos..out.out_pos + n]);
            out.out_pos += n;
            written += n;
            let status = if out.out_pos < out.pos {
                Some(Status::Ok)
            } else if self.stage == Stage::End {
                if consumed < input.len() || self.start < self.held.len() {
                    return Err(Error::TrailingData);
                }
                Some(Status::StreamEnd)
            } else {
                None
            };
            if let Some(status) = status {
                return Ok(StreamResult {
                    consumed,
                    written,
                    status,
                });
            }

            if self.held.len() - self.start < self.need {
                if consumed == input.len() {
                    return Ok(StreamResult {
                        consumed,
                        written,
                        status: Status::Ok,
                    });
                }
                consumed += self.hold(&input[consumed..]);
                continue;
            }
            if !self.advance()? {
                self.need = self.held.len() - self.start + 1;
            }
        }
    }

    /// Holds what of `input` the next step may need. Returns how much.
    fn hold(&mut self, input: &[u8]) -> usize {
        if self.start > 0 && self.start >= self.held.len() / 2 {
            self.held.drain(..self.start);
            self.start = 0;
        }
        let held = self.held.len() - self.start;
        let n = input.len().min(CHUNK.max(held));
        self.held.extend_from_slice(&input[..n]);
        n
    }

    /// Runs the stage as far as the held input goes. Returns whether it
    /// got anywhere.
    fn advance(&mut self) -> Result<bool, Error> {
        // Taken so the stages can borrow `self` while reading it.
        let held = core::mem::take(&mut self.held);
        let advanced = self.advance_in(&held[self.start..]);
        self.held = held;
        advanced
    }

    fn advance_in(&mut self, held: &[u8]) -> Result<bool, Error> {
        let mut br = BitReader::new(held);
        br.skip(self.bit);
        let before = br.position();
        match self.stage {
            Stage::Header => {
                let window = read_window(&mut br);
                if br.overflowed() {
                    return Ok(false);
                }
                self.window = window?;
                self.stage = Stage::MetaHeader;
            }
            Stage::MetaHeader => match self.meta_header(&mut br)? {
                Some(stage) => self.stage = stage,
                None => return Ok(false),
            },
            Stage::Commands { end, last } => {
                let mut out = Output {
                    dst: &mut self.out.buf,
                    pos: self.out.pos,
                    end,
                    before: self.out.before,
                    window: self.window,
                    pause: self.out.pos + PAUSE,
                };
                let stop = self.meta.run(&mut self.state, &mut br, &mut out)?;
                let progress = out.pos > self.out.pos || br.position() > before;
                self.out.pos = out.pos;
                match stop {
                    Stop::Done => {
                        self.stage = if last {
                            Stage::Finish
                        } else {
                            Stage::MetaHeader
                        };
                    }
                    Stop::NeedInput if !progress => return Ok(false),
                    Stop::Pause | Stop::NeedInput => {}
                }
            }
            Stage::Copy { left } => {
                let n = left.min(held.len());
                if n == 0 {
                    return Ok(false);
                }
                let out = &mut self.out;
                out.buf[out.pos..out.pos + n].copy_from_slice(&held[..n]);
                out.pos += n;
                br.seek(n);
                self.stage = if n == left {
                    Stage::MetaHeader
                } else {
                    Stage::Copy { left: left - n }
                };
            }
            Stage::Skip { left, last } => {
                let n = left.min(held.len());
                if n == 0 && left > 0 {
                    return Ok(false);
                }
                br.seek(n);
                self.stage = match (n == left, last) {
                    (false, _) => Stage::Skip {
                        left: left - n,
                        last,
                    },
                    (true, false) => Stage::MetaHeader,
                    (true, true) => Stage::Finish,
                };
            }
            Stage::Finish => {
                if !br.align() {
                    return Err(Error::InvalidHeader);
                }
                self.stage = Stage::End;
            }
            Stage::End => {}
        }
        let position = br.position();
        self.start += position / 8;
        #[allow(clippy::cast_possible_truncation)] // < 8
        let bit = (position % 8) as u32;
        self.bit = bit;
        self.need = 0;
        Ok(true)
    }

    /// Reads a meta-block header, and a compressed one's prefix codes.
    /// Returns the next stage, or `None` if the input ran out.
    fn meta_header(&mut self, br: &mut BitReader<'_>) -> Result<Option<Stage>, Error> {
        let header = read_meta_header(br);
        if br.overflowed() {
            return Ok(None);
        }
        let stage = match header? {
            MetaHeader::LastEmpty => Stage::Finish,
            MetaHeader::Metadata { len, last } => {
                if !br.align() {
                    return Err(Error::InvalidHeader);
                }
                Stage::Skip { left: len, last }
            }
            MetaHeader::Uncompressed { len } => {
                if !br.align() {
                    return Err(Error::InvalidHeader);
                }
                self.out.make_room(len, self.window);
                Stage::Copy { left: len }
            }
            MetaHeader::Compressed { len, last } => {
                let blocks = self.meta.read(br);
                if br.overflowed() {
                    return Ok(None);
                }
                self.state.blocks = blocks?;
                self.out.make_room(len, self.window);
                Stage::Commands {
                    end: self.out.pos + len,
                    last,
                }
            }
        };
        Ok(Some(stage))
    }
}
