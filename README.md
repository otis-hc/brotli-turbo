# brotli-turbo

[![crates.io](https://img.shields.io/crates/v/brotli-turbo)](https://crates.io/crates/brotli-turbo)
[![docs.rs](https://img.shields.io/docsrs/brotli-turbo)](https://docs.rs/brotli-turbo)
[![MSRV](https://img.shields.io/crates/msrv/brotli-turbo)](https://crates.io/crates/brotli-turbo)
[![License](https://img.shields.io/crates/l/brotli-turbo)](https://crates.io/crates/brotli-turbo)

**A Brotli codec in safe Rust with smaller output than Google's C library at every
level, faster compression from level 2 up (3.7× at level 9), and 30% faster decoding.**

* **Standard streams.** Any Brotli decoder reads the output, and this one reads any
  stream, including ones that use the static dictionary, context modeling and block
  switching.
* **Levels 1–9**, with libzstd's `fast`, `dfast`, `greedy`, `lazy` and `lazy2` match
  finders and parameters (by way of [`zstd-turbo`](https://crates.io/crates/zstd-turbo)).
  Literals are coded by context at every level.
* **Decoding** is 30% faster than the C library's.
* **Safe.** `#![forbid(unsafe_code)]`, `no_std` with `alloc` (`default-features = false`),
  no dependencies.
* **Streaming.** Works in pieces of any size, with `Read`/`Write` adapters under `std` (on by default).

## Quick start

```rust
use brotli_turbo::{compress, decompress, Level};

let data = b"Speed and Safety, Speed and Safety, Speed and Safety";
let compressed = compress(data, Level::DEFAULT);
assert_eq!(decompress(&compressed).unwrap(), data);
```

### Many buffers, no allocation

`Compressor` and `Decompressor` keep their match-finder and prefix-code tables between
calls, and the `_into` methods write into your own buffer, sized by `compress_bound`.

```rust
use brotli_turbo::{compress_bound, Compressor, Decompressor, Level};

let data = [42u8; 4096];
let mut compressor = Compressor::new(Level::FASTEST);
let mut packed = vec![0; compress_bound(data.len())];
let len = compressor.compress_into(&data, &mut packed).unwrap();

let mut out = [0u8; 4096];
let n = Decompressor::new()
    .decompress_into(&packed[..len], &mut out)
    .unwrap();
assert_eq!(&out[..n], &data);
```

With untrusted input, use `decompress_into`. A stream of a few bytes can expand to
gigabytes, and the buffer's size limits how much output you accept.

### Streaming

`CompressStream` and `DecompressStream` work like the C library's streams, with block and
finish flushes. With `std`, `io::Encoder` and `io::Decoder` wrap them as `Write` and
`Read`.

## Benchmarks

`cargo bench` ([criterion.rs](https://github.com/bheisler/criterion.rs)) on an AWS
`c7i.large` (Intel Xeon Platinum 8488C), with `dickens`, `ooffice`, `xml` and `x-ray` from
the [Silesia corpus](https://sun.aei.polsl.pl/~sdeor/index.php?page=silesia) (30 MB);
MiB/s are over the four files. The other libraries run at the quality of the same number as
the level, with the same 4 MiB window:

* [Google's C library](https://github.com/google/brotli), through
  [`brotlic`](https://crates.io/crates/brotlic);
* [`brotli`](https://crates.io/crates/brotli), Dropbox's Rust port of it;
* [`mbrotli`](https://crates.io/crates/mbrotli), whose output is the same as the C
  library's;
* [`burli`](https://crates.io/crates/burli), which has qualities up to 5.

Compression, MiB/s:

| Library | L1 | L5 | L9 |
| :--- | ---: | ---: | ---: |
| **brotli-turbo** | 204 | **61.1** | **24.4** |
| C | 234 | 40.7 | 6.6 |
| mbrotli | 258 | 45.9 | 7.7 |
| burli | **290** | 48.2 | — |
| brotli | 91 | 25.6 | 5.0 |

Compressed size, % of the input:

| Library | L1 | L5 | L9 |
| :--- | ---: | ---: | ---: |
| **brotli-turbo** | **44.0** | **40.0** | **38.1** |
| C, mbrotli | 49.6 | 40.6 | 38.8 |
| burli | 46.8 | 41.9 | — |
| brotli | 59.0 | 42.1 | 39.1 |

At level 1, `brotli-turbo` codes literals by context, which the others don't at their
quality 1: its output is 3–6 points smaller, and it's 13–30% slower. From level 2 it's
both smaller and faster than each of them.

Decoding `brotli`'s quality-5 stream:

| Library | MiB/s | Language |
| :--- | ---: | :--- |
| **brotli-turbo** | **406** | safe Rust |
| mbrotli | 357 | safe Rust, with SIMD from `fearless_simd` |
| brotli | 317 | safe Rust |
| C | 313 | C |
| burli | 310 | safe Rust |

<details>
<summary>Reproducing</summary>

From a checkout:

```bash
mkdir -p target/silesia
curl -sSfLo target/silesia.zip \
  https://sun.aei.polsl.pl/~sdeor/corpus/silesia.zip
unzip -q target/silesia.zip -d target/silesia

BENCH_TARGET=all BENCH_LEVELS=1,5,9 cargo bench
```

`BENCH_TARGET` takes a comma-separated list of `turbo` (default), `c`, `brotli`,
`mbrotli`, `burli`, or `all`. `BENCH_FILES` picks Silesia files and `BENCH_LEVELS` the
levels (default `1,5`). The run prints each file's compressed size first, and checks that
`brotli-turbo` decodes every library's streams and every library decodes its own.

</details>

## Safety

`#![forbid(unsafe_code)]`: every buffer access is bounds-checked, so a bug means a panic or
wrong output, never memory corruption. The hot loops keep the checks cheap by running only
while there's a fixed margin of input and output left.

The decoder validates every header, prefix code, context map, distance and padding bit
RFC 7932 defines. Malformed input is an `Error`. Correctness is covered by:

* round trips of random inputs across the levels, with sizes around the meta-block
  boundaries, decoded by both this crate and Dropbox's `brotli`;
* streams from `brotli` at qualities 0–11 and window sizes from 1 KiB to 16 MiB;
* streaming in random piece sizes, with and without flushes;
* truncated, padded and bit-flipped streams, which fail cleanly with no panic or hang;
* a `cargo-fuzz` target that checks round trips, whole and streamed, and feeds arbitrary
  input to the decoders: the streaming decoder accepts exactly what the whole-buffer one
  does, and `brotli` decodes whatever they accept to the same bytes.

## FAQ

**Is the output standard?** Yes. Any Brotli decoder reads it.

**Do the levels match the C library's qualities?** No. The levels use libzstd's match
finders (by way of `zstd-turbo`) with their own parameters, not Brotli's quality of
that number.
Each meta-block has one block type per category, and the window is at most 4 MiB.

**Does the encoder use the static dictionary?** No. The decoder reads streams that
reference it, but the encoder doesn't emit such references.

## Acknowledgements

* **Jyrki Alakuijala, Zoltán Szabadka and the [Brotli](https://github.com/google/brotli)
  authors (MIT).** The format ([RFC 7932](https://www.rfc-editor.org/rfc/rfc7932)), its
  static dictionary and transforms.
* **Yann Collet and the [zstd](https://github.com/facebook/zstd) authors (BSD).** The
  match finders and level parameters, via `zstd-turbo`.
* **Alistair Moffat and Jyrki Katajainen,** "In-Place Calculation of Minimum-Redundancy
  Codes" (1995), for the prefix code lengths.

## License

Licensed under either [0BSD](https://opensource.org/license/0bsd) or
[Apache-2.0](https://opensource.org/license/apache-2-0), at your option. Unless you
explicitly state otherwise, any contribution intentionally submitted for inclusion in this
crate shall be licensed as above, without any additional terms or conditions.
