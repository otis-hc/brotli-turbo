//! The public API, checked against Dropbox's `brotli`, a port of the C
//! library.
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

use brotli_turbo::{Compressor, Decompressor, Error, Level, compress_bound};
use rand::RngExt;

mod common;
use common::{compressible, random_bytes};

/// Sizes around the edges: empty, tiny, a meta-block (256 KiB) and either
/// side of it, and a few multi-block inputs.
fn inputs() -> Vec<Vec<u8>> {
    let mut rng = rand::rng();
    let mut sizes = vec![
        0, 1, 2, 3, 8, 9, 63, 64, 255, 256, 1000, 262_143, 262_144, 262_145, 700_000,
    ];
    sizes.extend((0..6).map(|_| rng.random_range(0..5000)));
    let periodic = b"abc".repeat(200_000);
    sizes
        .into_iter()
        .flat_map(|len| [compressible(len), random_bytes(len)])
        .chain([vec![0; 600_000], vec![0xAB; 3], periodic])
        .collect()
}

fn reference_compress(input: &[u8], quality: i32, lgwin: i32) -> Vec<u8> {
    let params = brotli::enc::BrotliEncoderParams {
        quality,
        lgwin,
        ..Default::default()
    };
    let mut out = Vec::new();
    brotli::BrotliCompress(&mut &input[..], &mut out, &params).unwrap();
    out
}

fn reference_decompress(stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    brotli::BrotliDecompress(&mut &stream[..], &mut out).unwrap();
    out
}

#[test]
fn roundtrip_through_reference() {
    let mut rng = rand::rng();
    let mut decompressor = Decompressor::new();
    for input in inputs() {
        for level in [1, rng.random_range(2..=4), rng.random_range(5..=8), 9] {
            let ctx = format!("level {level}, len {}", input.len());
            let compressed = Compressor::new(Level::new(level).unwrap()).compress(&input);
            assert!(
                compressed.len() <= compress_bound(input.len()),
                "bound: {ctx}"
            );
            assert!(reference_decompress(&compressed) == input, "brotli: {ctx}");
            assert!(
                decompressor.decompress(&compressed).unwrap() == input,
                "{ctx}"
            );

            let mut out = vec![0; input.len()];
            let n = decompressor.decompress_into(&compressed, &mut out).unwrap();
            assert!(n == input.len() && out == input, "decompress_into: {ctx}");
            if !input.is_empty() {
                let short = decompressor.decompress_into(&compressed, &mut out[..n - 1]);
                assert_eq!(short, Err(Error::BufferTooSmall), "{ctx}");
            }
        }
    }
}

/// Every quality, whose streams use different parts of the format: the
/// static dictionary, block switching and context maps from quality 4 up,
/// and NPOSTFIX/NDIRECT at 10 and 11.
#[test]
fn decodes_reference_streams() {
    let mut rng = rand::rng();
    let mut decompressor = Decompressor::new();
    let text =
        b"The quick brown fox jumps over the lazy dog, and then some more words. ".repeat(500);
    for input in inputs().into_iter().chain([text]) {
        for quality in 0..=11 {
            // The top qualities are slow on the big inputs.
            if quality >= 10 && input.len() > 300_000 {
                continue;
            }
            let lgwin = [10, 16, 22, 24][rng.random_range(0..4)];
            let stream = reference_compress(&input, quality, lgwin);
            assert!(
                decompressor.decompress(&stream).unwrap() == input,
                "quality {quality}, lgwin {lgwin}, len {}",
                input.len()
            );
        }
    }
}

#[test]
fn compress_into_respects_the_buffer() {
    let input = random_bytes(600_000);
    let mut compressor = Compressor::new(Level::FASTEST);
    let expected = compressor.compress(&input);
    let mut out = vec![0; compress_bound(input.len())];
    let n = compressor.compress_into(&input, &mut out).unwrap();
    assert_eq!(out[..n], expected);
    assert_eq!(
        compressor.compress_into(&input, &mut out[..n - 1]),
        Err(Error::BufferTooSmall)
    );
}

#[test]
fn rejects_damaged_streams() {
    let mut rng = rand::rng();
    let mut decompressor = Decompressor::new();
    let input = compressible(300_000);
    let compressed = brotli_turbo::compress(&input, Level::DEFAULT);

    let mut trailing = compressed.clone();
    trailing.push(0);
    assert_eq!(decompressor.decompress(&trailing), Err(Error::TrailingData));
    for len in [0, 1, 4, 20, compressed.len() / 2, compressed.len() - 1] {
        assert!(
            decompressor.decompress(&compressed[..len]).is_err(),
            "truncated to {len}"
        );
    }

    // Brotli has no checksum: damage must surface as an error or other
    // output, never as a panic or a hang.
    let mut out = vec![0; 1 << 20];
    for _ in 0..1000 {
        let mut damaged = compressed.clone();
        for _ in 0..rng.random_range(1..4) {
            let i = rng.random_range(0..damaged.len());
            damaged[i] ^= 1 << rng.random_range(0..8);
        }
        let _ = decompressor.decompress_into(&damaged, &mut out);
    }
    for _ in 0..2000 {
        let garbage = random_bytes(rng.random_range(0..2000));
        let _ = decompressor.decompress_into(&garbage, &mut out);
    }
}
