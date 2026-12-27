# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Pre-1.0, a minor bump (`0.x`) is where breaking changes land; patch releases stay
compatible.

## [0.1.0] - 2026-12-19

### Added

- Brotli (RFC 7932) encoder and decoder, behind `compress` / `decompress` and
  the reusable `Compressor` and `Decompressor`. The output is a standard Brotli
  stream. The decoder reads any stream, including ones that use the static
  dictionary, context modeling and block switching.
- `compress_into` and `decompress_into` write to caller-owned buffers;
  `compress_bound` sizes the output for any input.
- Levels 1–9, with zstd-turbo's match finders: `fast` (1–3, hash tables of
  2^14–2^16 entries, 7-byte minimum match), `dfast` (4, 6-byte minimum match),
  `greedy` (5), `lazy` (6–7) and `lazy2` (8–9), over a window of up to 4 MiB.
  `dfast` skips matches that would likely cost more bits than their literals,
  by the C library's backward reference score.
- Literals are coded by context at every level, and contexts with similar
  statistics share a prefix code. At levels 1–5 the context mode and clusters
  come from a sample of every 64th byte, with at most 16 clusters; levels 6–9
  choose them from all literals. A meta-block that would come out larger than
  its input is stored.
- Streaming: `CompressStream` and `DecompressStream` take input and give
  output in pieces of any size, with `Flush`, `Status` and `StreamResult`.
  Unflushed, the encoder's output doesn't depend on the piece sizes;
  `Flush::Block` makes everything so far decodable. The stream decoder stops
  at the stream's end and reports exactly how much input it used.
- A `std` feature, on by default, with `io::Encoder` (`Write`) and
  `io::Decoder` (`BufRead` to `Read`) adapters.
- `no_std` with `alloc`, `#![forbid(unsafe_code)]`, no runtime dependencies.
- Round-trip tests against Dropbox's `brotli`, a `cargo-fuzz` target covering
  the whole-buffer and streaming APIs, and a Criterion comparison against
  Google's C library (through `brotlic`), `brotli`, `mbrotli` and `burli` on
  the Silesia corpus.

[0.1.0]: https://crates.io/crates/brotli-turbo/0.1.0
