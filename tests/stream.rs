//! The streaming encoder and decoder, fed in random pieces.
#![allow(clippy::unwrap_used, missing_docs)]

use brotli_turbo::{CompressStream, DecompressStream, Error, Flush, Level, Status, compress};
use rand::RngExt;

mod common;
use common::{compressible, random_bytes};

fn reference_decompress(stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    brotli::BrotliDecompress(&mut &stream[..], &mut out).unwrap();
    out
}

/// A random piece length: often tiny, to stop mid-header and mid-command.
fn piece_len(max: usize) -> usize {
    let mut rng = rand::rng();
    let limit = if rng.random_bool(0.3) { 8 } else { 20_000 };
    rng.random_range(0..=max.min(limit))
}

/// Several meta-blocks, with matches across meta-block and piece
/// boundaries.
fn sample() -> Vec<u8> {
    [
        compressible(250_000),
        random_bytes(70_000),
        vec![0; 300_000],
        compressible(100_000),
    ]
    .concat()
}

/// Compresses `input` in random pieces into random-sized output.
fn compress_in_pieces(stream: &mut CompressStream, mut input: &[u8], flush: Flush) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0; 50_000];
    loop {
        let piece = piece_len(input.len());
        let room = 1 + piece_len(buf.len() - 1);
        let r = stream.compress(&input[..piece], &mut buf[..room], flush);
        out.extend_from_slice(&buf[..r.written]);
        input = &input[r.consumed..];
        let done = match flush {
            Flush::Finish => r.status == Status::StreamEnd,
            _ => input.is_empty() && r.written < room,
        };
        if done {
            return out;
        }
    }
}

/// Decompresses all of `input` in random pieces, until the input runs out
/// and the decoder has nothing more to write.
fn decompress_in_pieces(
    stream: &mut DecompressStream,
    mut input: &[u8],
    out: &mut Vec<u8>,
) -> Result<Status, Error> {
    let mut buf = vec![0; 50_000];
    loop {
        let piece = piece_len(input.len());
        let room = 1 + piece_len(buf.len() - 1);
        let r = stream.decompress(&input[..piece], &mut buf[..room])?;
        out.extend_from_slice(&buf[..r.written]);
        input = &input[r.consumed..];
        if input.is_empty() && r.written < room {
            return Ok(r.status);
        }
    }
}

#[test]
fn unflushed_output_ignores_piece_sizes() {
    let data = sample();
    let level = Level::new(rand::rng().random_range(1..=9)).unwrap();
    let mut stream = CompressStream::new(level);
    let streams = [(); 2].map(|()| {
        stream.reset();
        let mut out = compress_in_pieces(&mut stream, &data, Flush::None);
        out.extend(compress_in_pieces(&mut stream, &[], Flush::Finish));
        out
    });
    assert_eq!(streams[0], streams[1], "{level:?}");
    assert!(reference_decompress(&streams[0]) == data);
    let mut out = Vec::new();
    let r = decompress_in_pieces(&mut DecompressStream::new(), &streams[1], &mut out);
    assert_eq!(r, Ok(Status::StreamEnd));
    assert!(out == data);
}

#[test]
fn block_flushes_roundtrip() {
    let mut rng = rand::rng();
    let data = sample();
    let mut encoder = CompressStream::new(Level::new(rng.random_range(1..=9)).unwrap());
    let mut compressed = Vec::new();
    let mut sent = 0;
    while sent < data.len() {
        let end = (sent + rng.random_range(0..200_000)).min(data.len());
        let flushed = compress_in_pieces(&mut encoder, &data[sent..end], Flush::Block);
        compressed.extend(flushed);
        // Everything sent so far decodes.
        let mut out = Vec::new();
        let r = decompress_in_pieces(&mut DecompressStream::new(), &compressed, &mut out);
        assert!(r == Ok(Status::Ok) && out == data[..end]);
        sent = end;
    }
    compressed.extend(compress_in_pieces(&mut encoder, &[], Flush::Finish));
    assert!(reference_decompress(&compressed) == data);
}

#[test]
fn decoder_stops_at_the_stream_end() {
    let data = sample();
    let stream_bytes = compress(&data, Level::FASTEST);
    let mut stream = DecompressStream::new();
    let mut out = Vec::new();

    let (head, last) = stream_bytes.split_at(stream_bytes.len() - 1);
    assert_eq!(
        decompress_in_pieces(&mut stream, head, &mut out),
        Ok(Status::Ok)
    );
    let mut buf = vec![0; data.len()];
    let r = stream.decompress(last, &mut buf).unwrap();
    assert_eq!((r.consumed, r.status), (1, Status::StreamEnd));
    out.extend_from_slice(&buf[..r.written]);
    assert!(out == data);
    assert_eq!(
        stream.decompress(b"junk", &mut [0; 16]),
        Err(Error::TrailingData)
    );
}

#[cfg(feature = "std")]
#[test]
fn io_adapters_roundtrip() {
    use std::io::{BufReader, ErrorKind, Read, Write};

    let mut rng = rand::rng();
    let data = compressible(400_000);
    let mut encoder = brotli_turbo::io::Encoder::new(Vec::new(), Level::FASTEST);
    for piece in data.chunks(rng.random_range(1..70_000)) {
        encoder.write_all(piece).unwrap();
    }
    encoder.flush().unwrap();
    let compressed = encoder.finish().unwrap();

    let reader = BufReader::with_capacity(rng.random_range(1..5000), &compressed[..]);
    let mut decoded = Vec::new();
    brotli_turbo::io::Decoder::new(reader)
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, data);

    let truncated = &compressed[..compressed.len() - 1];
    let error = brotli_turbo::io::Decoder::new(truncated)
        .read_to_end(&mut Vec::new())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
}
