//! The static dictionary and its word transforms (RFC 7932 §8,
//! Appendices A and B).

use crate::tables::{MAX_WORD_LEN, MIN_WORD_LEN};

/// The dictionary's words, grouped by length.
pub(crate) static DICT: &[u8; 122_784] = include_bytes!("dictionary.bin");

/// Log2 of the number of words of each length.
pub(crate) const NDBITS: [u8; MAX_WORD_LEN + 1] = [
    0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5,
];

/// Where the words of each length start in [`DICT`].
const OFFSETS: [usize; MAX_WORD_LEN + 2] = {
    let mut offsets = [0; MAX_WORD_LEN + 2];
    let mut len = MIN_WORD_LEN;
    while len <= MAX_WORD_LEN {
        offsets[len + 1] = offsets[len] + (len << NDBITS[len]);
        len += 1;
    }
    offsets
};

/// Number of transforms.
pub(crate) const NUM_TRANSFORMS: usize = 121;

/// Longest transformed word: a 24-byte word with 13 bytes of prefix and
/// suffix.
pub(crate) const MAX_TRANSFORMED_LEN: usize = 37;

/// What a transform does to the word between its prefix and suffix.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Identity,
    FermentFirst,
    FermentAll,
    OmitFirst(u8),
    OmitLast(u8),
}

use Kind::{FermentAll, FermentFirst, Identity, OmitFirst, OmitLast};

/// Each transform's prefix, kind and suffix.
pub(crate) const TRANSFORMS: [(&[u8], Kind, &[u8]); 121] = [
    (b"", Identity, b""),
    (b"", Identity, b" "),
    (b" ", Identity, b" "),
    (b"", OmitFirst(1), b""),
    (b"", FermentFirst, b" "),
    (b"", Identity, b" the "),
    (b" ", Identity, b""),
    (b"s ", Identity, b" "),
    (b"", Identity, b" of "),
    (b"", FermentFirst, b""),
    (b"", Identity, b" and "),
    (b"", OmitFirst(2), b""),
    (b"", OmitLast(1), b""),
    (b", ", Identity, b" "),
    (b"", Identity, b", "),
    (b" ", FermentFirst, b" "),
    (b"", Identity, b" in "),
    (b"", Identity, b" to "),
    (b"e ", Identity, b" "),
    (b"", Identity, b"\""),
    (b"", Identity, b"."),
    (b"", Identity, b"\">"),
    (b"", Identity, b"\n"),
    (b"", OmitLast(3), b""),
    (b"", Identity, b"]"),
    (b"", Identity, b" for "),
    (b"", OmitFirst(3), b""),
    (b"", OmitLast(2), b""),
    (b"", Identity, b" a "),
    (b"", Identity, b" that "),
    (b" ", FermentFirst, b""),
    (b"", Identity, b". "),
    (b".", Identity, b""),
    (b" ", Identity, b", "),
    (b"", OmitFirst(4), b""),
    (b"", Identity, b" with "),
    (b"", Identity, b"'"),
    (b"", Identity, b" from "),
    (b"", Identity, b" by "),
    (b"", OmitFirst(5), b""),
    (b"", OmitFirst(6), b""),
    (b" the ", Identity, b""),
    (b"", OmitLast(4), b""),
    (b"", Identity, b". The "),
    (b"", FermentAll, b""),
    (b"", Identity, b" on "),
    (b"", Identity, b" as "),
    (b"", Identity, b" is "),
    (b"", OmitLast(7), b""),
    (b"", OmitLast(1), b"ing "),
    (b"", Identity, b"\n\t"),
    (b"", Identity, b":"),
    (b" ", Identity, b". "),
    (b"", Identity, b"ed "),
    (b"", OmitFirst(9), b""),
    (b"", OmitFirst(7), b""),
    (b"", OmitLast(6), b""),
    (b"", Identity, b"("),
    (b"", FermentFirst, b", "),
    (b"", OmitLast(8), b""),
    (b"", Identity, b" at "),
    (b"", Identity, b"ly "),
    (b" the ", Identity, b" of "),
    (b"", OmitLast(5), b""),
    (b"", OmitLast(9), b""),
    (b" ", FermentFirst, b", "),
    (b"", FermentFirst, b"\""),
    (b".", Identity, b"("),
    (b"", FermentAll, b" "),
    (b"", FermentFirst, b"\">"),
    (b"", Identity, b"=\""),
    (b" ", Identity, b"."),
    (b".com/", Identity, b""),
    (b" the ", Identity, b" of the "),
    (b"", FermentFirst, b"'"),
    (b"", Identity, b". This "),
    (b"", Identity, b","),
    (b".", Identity, b" "),
    (b"", FermentFirst, b"("),
    (b"", FermentFirst, b"."),
    (b"", Identity, b" not "),
    (b" ", Identity, b"=\""),
    (b"", Identity, b"er "),
    (b" ", FermentAll, b" "),
    (b"", Identity, b"al "),
    (b" ", FermentAll, b""),
    (b"", Identity, b"='"),
    (b"", FermentAll, b"\""),
    (b"", FermentFirst, b". "),
    (b" ", Identity, b"("),
    (b"", Identity, b"ful "),
    (b" ", FermentFirst, b". "),
    (b"", Identity, b"ive "),
    (b"", Identity, b"less "),
    (b"", FermentAll, b"'"),
    (b"", Identity, b"est "),
    (b" ", FermentFirst, b"."),
    (b"", FermentAll, b"\">"),
    (b" ", Identity, b"='"),
    (b"", FermentFirst, b","),
    (b"", Identity, b"ize "),
    (b"", FermentAll, b"."),
    (b"\xc2\xa0", Identity, b""),
    (b" ", Identity, b","),
    (b"", FermentFirst, b"=\""),
    (b"", FermentAll, b"=\""),
    (b"", Identity, b"ous "),
    (b"", FermentAll, b", "),
    (b"", FermentFirst, b"='"),
    (b" ", FermentFirst, b","),
    (b" ", FermentAll, b"=\""),
    (b" ", FermentAll, b", "),
    (b"", FermentAll, b","),
    (b"", FermentAll, b"("),
    (b"", FermentAll, b". "),
    (b" ", FermentAll, b"."),
    (b"", FermentAll, b"='"),
    (b" ", FermentAll, b". "),
    (b" ", FermentFirst, b"=\""),
    (b" ", FermentAll, b"='"),
    (b" ", FermentFirst, b"='"),
];

/// Writes word `index` of length `len`, transformed by `transform`, to
/// the start of `out`. Returns its length.
pub(crate) fn transformed_word(
    len: usize,
    index: usize,
    transform: usize,
    out: &mut [u8; MAX_TRANSFORMED_LEN],
) -> usize {
    let start = OFFSETS[len] + index * len;
    let mut word = &DICT[start..start + len];
    let (prefix, kind, suffix) = TRANSFORMS[transform];
    match kind {
        OmitFirst(n) => word = word.get(usize::from(n)..).unwrap_or_default(),
        OmitLast(n) => word = &word[..len.saturating_sub(usize::from(n))],
        Identity | FermentFirst | FermentAll => {}
    }
    let mut n = prefix.len();
    out[..n].copy_from_slice(prefix);
    out[n..n + word.len()].copy_from_slice(word);
    let body = &mut out[n..n + word.len()];
    match kind {
        FermentFirst if !body.is_empty() => {
            ferment(body, 0);
        }
        FermentAll => {
            let mut i = 0;
            while i < body.len() {
                i += ferment(body, i);
            }
        }
        _ => {}
    }
    n += word.len();
    out[n..n + suffix.len()].copy_from_slice(suffix);
    n + suffix.len()
}

/// Upper-cases the character at `word[at]`, as the RFC's `Ferment`.
/// Returns its length in bytes.
const fn ferment(word: &mut [u8], at: usize) -> usize {
    let len = word.len();
    match word[at] {
        b @ 0..192 => {
            if b.is_ascii_lowercase() {
                word[at] ^= 32;
            }
            1
        }
        192..224 => {
            if at + 1 < len {
                word[at + 1] ^= 32;
            }
            2
        }
        _ => {
            if at + 2 < len {
                word[at + 2] ^= 5;
            }
            3
        }
    }
}
