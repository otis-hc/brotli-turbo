//! # Brotli Turbo
//!
//! A Brotli (RFC 7932) codec in safe Rust, built for throughput on whole
//! buffers, with a streaming API on top.
//!
//! The crate is `#![forbid(unsafe_code)]` and `no_std` (it needs `alloc`;
//! the default `std` feature adds the [`io`] adapters). It has no
//! dependencies.
//!
//! Its output is a standard Brotli stream that any Brotli decoder reads,
//! and it reads any Brotli stream, including those that use the static
//! dictionary, context modeling and block switching.
//!
//! ## Usage
//!
//! ```rust
//! use brotli_turbo::{compress, decompress, Level};
//!
//! let data = b"Speed and Safety, Speed and Safety, Speed and Safety";
//! let compressed = compress(data, Level::DEFAULT);
//! assert_eq!(decompress(&compressed).unwrap(), data);
//! ```
//!
//! To compress or decompress many buffers, keep a [`Compressor`] or
//! [`Decompressor`]: they hold the match-finder and prefix-code tables a
//! call would otherwise allocate. The `_into` methods write into your own
//! buffer:
//!
//! ```rust
//! use brotli_turbo::{compress_bound, Compressor, Decompressor, Level};
//!
//! let data = [42u8; 4096];
//! let mut compressor = Compressor::new(Level::FASTEST);
//! let mut compressed = vec![0; compress_bound(data.len())];
//! let len = compressor.compress_into(&data, &mut compressed).unwrap();
//!
//! let mut out = [0u8; 4096];
//! let n = Decompressor::new().decompress_into(&compressed[..len], &mut out).unwrap();
//! assert_eq!(&out[..n], &data);
//! ```
//!
//! ## Streaming
//!
//! [`CompressStream`] and [`DecompressStream`] take input and give output in
//! pieces of any size, as the C library's streams do, with [`Flush`] modes
//! for compressing. With the `std` feature, the [`io`] module wraps them as
//! [`std::io::Write`] and [`std::io::Read`]:
//!
//! ```rust
//! # #[cfg(feature = "std")] {
//! use std::io::{Read, Write};
//! use brotli_turbo::{io::{Decoder, Encoder}, Level};
//!
//! let mut encoder = Encoder::new(Vec::new(), Level::DEFAULT);
//! encoder.write_all(b"streamed, streamed, streamed").unwrap();
//! let compressed = encoder.finish().unwrap();
//!
//! let mut out = String::new();
//! Decoder::new(&compressed[..]).read_to_string(&mut out).unwrap();
//! assert_eq!(out, "streamed, streamed, streamed");
//! # }
//! ```
//!
//! ## Untrusted input
//!
//! Decoding validates every header, prefix code, context map, distance and
//! padding bit, and rejects malformed streams with an [`Error`]; it never
//! panics. [`decompress`] grows its output as needed, and a stream of a few
//! bytes can expand to gigabytes: with untrusted input, use
//! [`Decompressor::decompress_into`] with a buffer of the most you're
//! willing to accept.

#![no_std]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(elided_lifetimes_in_paths, unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod decode;
mod dictionary;
mod encode;
mod error;
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
pub mod io;
mod stream;
mod tables;

use alloc::vec::Vec;

pub use decode::{DecompressStream, Decompressor};
pub use encode::{CompressStream, Compressor, Level, compress_bound};
pub use error::Error;
pub use stream::{Flush, Status, StreamResult};

/// Compresses `input` as one Brotli stream at `level`.
///
/// Builds a [`Compressor`] each call; keep one to compress many inputs.
#[must_use]
pub fn compress(input: &[u8], level: Level) -> Vec<u8> {
    Compressor::new(level).compress(input)
}

/// Decompresses one Brotli stream.
///
/// # Errors
///
/// Any [`Error`] except [`Error::BufferTooSmall`] if `input` isn't a valid
/// stream with nothing after it.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, Error> {
    Decompressor::new().decompress(input)
}
