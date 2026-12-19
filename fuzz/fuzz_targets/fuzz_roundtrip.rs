#![no_main]

use std::io::Read;

use libfuzzer_sys::fuzz_target;
use brotli_turbo::{
    CompressStream, Compressor, DecompressStream, Decompressor, Error, Flush, Level, Status,
    compress_bound,
};

/// Caps decoded output, so a crafted stream can't exhaust memory.
const MAX_OUT: usize = 1 << 20;

fuzz_target!(|data: &[u8]| {
    let [mode, piece, data @ ..] = data else {
        return;
    };
    let level = Level::new(mode % 9 + 1).unwrap();
    let piece = usize::from(*piece) + 1;
    let mut decompressor = Decompressor::new();

    let compressed = Compressor::new(level).compress(data);
    assert!(compressed.len() <= compress_bound(data.len()));
    assert_eq!(decompressor.decompress(&compressed).unwrap(), data);
    assert_eq!(reference_decompress(&compressed).unwrap(), data);

    let streamed = compress_in_pieces(data, level, piece);
    assert_eq!(compress_in_pieces(data, level, usize::MAX), streamed);
    assert_eq!(reference_decompress(&streamed).unwrap(), data);
    assert_eq!(decompress_in_pieces(&compressed, piece).unwrap().as_deref(), Some(data));

    // Arbitrary bytes: no panic or hang, the streaming decoder accepts
    // exactly what the whole-buffer one does, and whatever we accept
    // `brotli` decodes alike.
    let mut out = vec![0; MAX_OUT];
    let whole = decompressor
        .decompress_into(data, &mut out)
        .ok()
        .map(|n| out[..n].to_vec());
    if let Some(whole) = &whole {
        assert_eq!(reference_decompress(data).as_ref(), Some(whole));
    }
    match decompress_in_pieces(data, piece) {
        Err(_) => assert_eq!(whole, None),
        Ok(streamed) => {
            if streamed.as_ref().is_none_or(|s| s.len() <= MAX_OUT) {
                assert_eq!(streamed, whole);
            }
        }
    }
});

fn compress_in_pieces(data: &[u8], level: Level, piece: usize) -> Vec<u8> {
    let mut stream = CompressStream::new(level);
    let mut chunk = vec![0; piece.min(1 << 16)];
    let (mut input, mut out) = (data, Vec::new());
    loop {
        let flush = if input.len() <= piece {
            Flush::Finish
        } else {
            Flush::None
        };
        let r = stream.compress(&input[..piece.min(input.len())], &mut chunk, flush);
        out.extend_from_slice(&chunk[..r.written]);
        input = &input[r.consumed..];
        if r.status == Status::StreamEnd {
            return out;
        }
    }
}

/// `Ok(None)` if the input is truncated or its output passes `MAX_OUT` by
/// a piece.
fn decompress_in_pieces(data: &[u8], piece: usize) -> Result<Option<Vec<u8>>, Error> {
    let mut stream = DecompressStream::new();
    let (mut input, mut out, mut chunk) = (data, Vec::new(), vec![0; piece]);
    loop {
        let fed = &input[..piece.min(input.len())];
        let r = stream.decompress(fed, &mut chunk)?;
        out.extend_from_slice(&chunk[..r.written]);
        input = &input[r.consumed..];
        if r.status == Status::StreamEnd && input.is_empty() {
            return Ok(Some(out));
        }
        if (fed.is_empty() && r.written == 0) || out.len() > MAX_OUT {
            return Ok(None);
        }
    }
}

fn reference_decompress(stream: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    brotli::Decompressor::new(stream, 4096)
        .take(MAX_OUT as u64 + 1)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}
