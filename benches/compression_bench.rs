//! Throughput of `brotli-turbo` against other Brotli codecs, on files of the
//! Silesia corpus:
//!
//! * `brotli` 9, Dropbox's Rust port of the C library;
//! * `brotlic`, bindings to Google's C library;
//! * `mbrotli` and `burli`, codecs in safe Rust.
//!
//! `brotli-turbo` compresses and decompresses through reusable state into
//! caller-owned buffers; the others through their one-shot functions, which
//! set up their state per call. Each compresses at the quality of the same
//! number as the level, with a 4 MiB window as `brotli-turbo` uses; `burli`
//! has no qualities above 5. All decoders decode the same stream, `brotli`'s
//! at quality 5, so they do the same work.
//!
//! The corpus is read from `BENCH_CORPUS` (default `target/silesia`); see the
//! README for fetching it. `BENCH_FILES` picks files and `BENCH_LEVELS`
//! levels, both comma-separated.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    clippy::cast_precision_loss // ratios of corpus file sizes
)]

use criterion::{
    BenchmarkId, Criterion, SamplingMode, Throughput, criterion_group, criterion_main,
};
use std::env;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::Duration;

use brotli_turbo::{Compressor, Decompressor, Level, compress_bound};

/// Whether `BENCH_TARGET` (comma-separated, default `turbo`) selects `target`:
/// `turbo`, a [`Rival::target`], or `all`.
fn should_run(target: &str) -> bool {
    let targets = env::var("BENCH_TARGET").unwrap_or_else(|_| "turbo".to_string());
    targets
        .split(',')
        .map(str::trim)
        .any(|t| t.eq_ignore_ascii_case(target) || t.eq_ignore_ascii_case("all"))
}

fn env_list(name: &str, default: &str) -> Vec<String> {
    env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn corpus() -> Vec<(String, Vec<u8>)> {
    let dir =
        PathBuf::from(env::var("BENCH_CORPUS").unwrap_or_else(|_| "target/silesia".to_string()));
    env_list("BENCH_FILES", "dickens,ooffice,xml,x-ray")
        .into_iter()
        .map(|name| {
            let path = dir.join(&name);
            let data = std::fs::read(&path)
                .map_err(|e| format!("{}: {e} (see README, Benchmarks)", path.display()))
                .unwrap();
            (name, data)
        })
        .collect()
}

fn levels() -> Vec<u8> {
    env_list("BENCH_LEVELS", "1,5")
        .iter()
        .map(|l| l.parse().expect("BENCH_LEVELS"))
        .collect()
}

const WINDOW_BITS: u8 = 22;

/// Another Brotli codec to measure against.
struct Rival {
    /// Its name in `BENCH_TARGET` and the benchmark IDs.
    target: &'static str,
    max_quality: u8,
    /// Compresses `input` at `quality` into `out`, returning the stream's
    /// length.
    compress: fn(input: &[u8], quality: u8, out: &mut [u8]) -> usize,
    /// Decompresses `input` into `out`, returning the output's length.
    decompress: fn(input: &[u8], out: &mut [u8]) -> usize,
}

const RIVALS: [Rival; 4] = [
    Rival {
        target: "brotli",
        max_quality: 11,
        compress: |input, quality, mut out| {
            let params = brotli::enc::BrotliEncoderParams {
                quality: quality.into(),
                lgwin: WINDOW_BITS.into(),
                ..Default::default()
            };
            brotli::BrotliCompress(&mut &input[..], &mut out, &params).unwrap()
        },
        decompress: |input, mut out| {
            let len = out.len();
            brotli::BrotliDecompress(&mut &input[..], &mut out).unwrap();
            len - out.len()
        },
    },
    Rival {
        target: "c",
        max_quality: 11,
        compress: |input, quality, out| {
            let quality = brotlic::Quality::new(quality).unwrap();
            let window = brotlic::WindowSize::new(WINDOW_BITS).unwrap();
            let mode = brotlic::CompressionMode::Generic;
            brotlic::compress(input, out, quality, window, mode).unwrap()
        },
        decompress: |input, out| brotlic::decompress(input, out).unwrap(),
    },
    Rival {
        target: "mbrotli",
        max_quality: 11,
        compress: |input, quality, out| {
            let quality = mbrotli::Quality::try_from(quality).unwrap();
            let config = mbrotli::EncoderConfig::new().with_quality(quality);
            let mut compressor = mbrotli::Compressor::new(config).unwrap();
            compressor.compress_to_slice(input, out).unwrap()
        },
        decompress: |input, out| {
            let mut decompressor =
                mbrotli::Decompressor::new(mbrotli::DecoderConfig::default()).unwrap();
            decompressor.decompress_to_slice(input, out).unwrap()
        },
    },
    Rival {
        target: "burli",
        max_quality: burli::MAX_QUALITY,
        compress: |input, quality, out| burli::compress_into_slice(input, out, quality).unwrap(),
        decompress: |input, out| burli::decompress_into_slice(input, out).unwrap(),
    },
];

/// Prints each encoder's compressed size per file and level, and checks
/// that every stream round-trips and every decoder decodes the reference.
fn report_ratios(files: &[(String, Vec<u8>)], levels: &[u8], reference: &[Vec<u8>]) {
    println!("\nCompressed size, % of input (lower is better):");
    print!("{:<10} {:>5} {:>12}", "file", "level", "brotli-turbo");
    for rival in &RIVALS {
        print!(" {:>8}", rival.target);
    }
    println!();

    let mut decompressor = Decompressor::new();
    for ((name, data), stream) in files.iter().zip(reference) {
        let mut out = vec![0; compress_bound(data.len())];
        let mut decoded = vec![0; data.len()];
        let pct = |n: usize| format!("{:.2}%", 100.0 * n as f64 / data.len() as f64);
        for &level in levels {
            let turbo = Compressor::new(Level::new(level).unwrap())
                .compress_into(data, &mut out)
                .unwrap();
            for rival in &RIVALS {
                assert_eq!((rival.decompress)(&out[..turbo], &mut decoded), data.len());
                assert!(
                    decoded == *data,
                    "{} decoding turbo's L{level} {name}",
                    rival.target
                );
            }
            print!("{name:<10} {level:>5} {:>12}", pct(turbo));

            for rival in &RIVALS {
                if level > rival.max_quality {
                    print!(" {:>8}", "-");
                    continue;
                }
                let len = (rival.compress)(data, level, &mut out);
                let n = decompressor
                    .decompress_into(&out[..len], &mut decoded)
                    .unwrap();
                assert!(
                    n == data.len() && decoded == *data,
                    "{}'s {name}",
                    rival.target
                );
                print!(" {:>8}", pct(len));
            }
            println!();
        }

        for rival in &RIVALS {
            decoded.fill(0);
            assert_eq!((rival.decompress)(stream, &mut decoded), data.len());
            assert!(decoded == *data, "{} decoding {name}", rival.target);
        }
    }
    println!();
}

fn bench_comparison(c: &mut Criterion) {
    let files = corpus();
    let levels = levels();

    let reference: Vec<Vec<u8>> = files
        .iter()
        .map(|(_, data)| {
            let mut out = vec![0; compress_bound(data.len())];
            let len = (RIVALS[0].compress)(data, 5, &mut out);
            out.truncate(len);
            out
        })
        .collect();
    report_ratios(&files, &levels, &reference);

    let mut group = c.benchmark_group("Brotli_Performances");
    group.warm_up_time(Duration::from_secs(2));
    group.measurement_time(Duration::from_secs(8));
    group.sample_size(10);
    group.sampling_mode(SamplingMode::Flat);
    group.noise_threshold(0.05);

    for ((name, data), stream) in files.iter().zip(&reference) {
        // Throughput counts uncompressed bytes for both directions.
        group.throughput(Throughput::Bytes(data.len() as u64));
        let mut out = vec![0; compress_bound(data.len())];

        for &level in &levels {
            if should_run("turbo") {
                let mut compressor = Compressor::new(Level::new(level).unwrap());
                group.bench_with_input(
                    BenchmarkId::new(format!("Compress/Turbo/L{level}"), name),
                    data,
                    |b, d| b.iter(|| compressor.compress_into(black_box(d), black_box(&mut out))),
                );
            }
            for rival in RIVALS
                .iter()
                .filter(|r| should_run(r.target) && level <= r.max_quality)
            {
                group.bench_with_input(
                    BenchmarkId::new(format!("Compress/{}/L{level}", rival.target), name),
                    data,
                    |b, d| b.iter(|| (rival.compress)(black_box(d), level, black_box(&mut out))),
                );
            }
        }

        let mut decoded = vec![0; data.len()];
        if should_run("turbo") {
            let mut decompressor = Decompressor::new();
            group.bench_with_input(
                BenchmarkId::new("Decompress/Turbo", name),
                stream,
                |b, s| {
                    b.iter(|| decompressor.decompress_into(black_box(s), black_box(&mut decoded)));
                },
            );
        }
        for rival in RIVALS.iter().filter(|r| should_run(r.target)) {
            group.bench_with_input(
                BenchmarkId::new(format!("Decompress/{}", rival.target), name),
                stream,
                |b, s| b.iter(|| (rival.decompress)(black_box(s), black_box(&mut decoded))),
            );
        }
    }

    group.finish();
}

criterion_group!(benches, bench_comparison);
criterion_main!(benches);
