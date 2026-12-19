//! The row hash match finder, for zstd's `greedy`, `lazy` and `lazy2`
//! (libzstd's `ZSTD_RowFindBestMatch` and `ZSTD_compressBlock_lazy_generic`).

use alloc::boxed::Box;
use alloc::vec;

use super::lz::{HASH_READ, SeqStore, common_len, hash, load_u32, load_u64, shift, table};

/// Positions hashed ahead of their insertion.
const CACHE: usize = 8;

/// A match: its length, and its offset or `None` for the last offset.
#[derive(Clone, Copy)]
struct Found {
    len: usize,
    offset: Option<usize>,
}

impl Found {
    /// zstd's estimate of a match's worth: its length against the bits
    /// its offset takes.
    #[allow(clippy::cast_possible_wrap)]
    fn gain(self, per_byte: i64) -> i64 {
        let off_base = self.offset.map_or(1, |o| o + 3);
        self.len as i64 * per_byte - i64::from(off_base.ilog2())
    }
}

/// A hash table of rows of 16, 32 or 64 positions, newest first from the
/// row's head. Each position has an 8-bit tag from its hash, so a search
/// only checks the positions whose tag matches.
pub(super) struct Row {
    positions: Box<[u32]>,
    /// The positions' tags. Slot 0 of each row holds the row's head
    /// instead, and no position.
    tags: Box<[u8]>,
    entries_log: u32,
    hash_bits: u32,
    attempts: usize,
    /// Positions after a match tried for a better one: 0, 1 or 2.
    lazy: u8,
    mls: u32,
    /// The hashes of the `CACHE` positions from `next_insert`.
    cache: [u32; CACHE],
    /// A search's positions to check, kept to not zero them each time.
    candidates: [u32; 64],
    next_insert: usize,
    /// Set after a long stretch without a match: then only the positions
    /// searched are inserted.
    skipping: bool,
    reps: [usize; 2],
}

const fn reaches(offset: usize, at: usize, window: usize) -> bool {
    offset != 0 && offset <= at && offset <= window
}

impl Row {
    pub(super) fn new(hash_log: u32, search_log: u32, min_match: u32, lazy: u8) -> Self {
        let entries_log = search_log.clamp(4, 6);
        Self {
            positions: table(hash_log),
            tags: vec![0; 1 << hash_log].into_boxed_slice(),
            entries_log,
            hash_bits: hash_log - entries_log + 8,
            attempts: 1 << search_log.min(entries_log),
            lazy,
            mls: min_match.clamp(4, 6),
            cache: [0; CACHE],
            candidates: [0; 64],
            next_insert: 0,
            skipping: false,
            reps: [1, 4],
        }
    }

    pub(super) fn reset(&mut self) {
        self.positions.fill(0);
        self.tags.fill(0);
        self.next_insert = 0;
        self.reps = [1, 4];
    }

    pub(super) fn shift(&mut self, by: u32) {
        shift(&mut self.positions, by);
        self.next_insert = self.next_insert.saturating_sub(by as usize);
    }

    #[allow(clippy::cast_possible_truncation)] // < 2^32
    fn hash<const MLS: u32>(&self, data: &[u8], p: usize) -> u32 {
        hash(load_u64(data, p), MLS, self.hash_bits) as u32
    }

    /// Hashes the positions from `from` into the cache, up to `limit`.
    fn fill_cache<const MLS: u32>(&mut self, data: &[u8], from: usize, limit: usize) {
        for p in from..(from + CACHE).min(limit + 1) {
            self.cache[p % CACHE] = self.hash::<MLS>(data, p);
        }
    }

    /// The hash of `p` from the cache, which takes that of `p + CACHE`.
    fn cached_hash<const MLS: u32>(&mut self, data: &[u8], p: usize) -> u32 {
        let next = self.hash::<MLS>(data, p + CACHE);
        core::mem::replace(&mut self.cache[p % CACHE], next)
    }

    /// Moves `row`'s head to the slot before it, which the newest position
    /// takes. Slot 0 is skipped: it holds the head.
    #[allow(clippy::cast_possible_truncation)] // < 64
    fn next_slot<const ENTRIES: usize>(&mut self, row: usize) -> usize {
        let mut slot = usize::from(self.tags[row]).wrapping_sub(1) % ENTRIES;
        if slot == 0 {
            slot = ENTRIES - 1;
        }
        self.tags[row] = slot as u8;
        slot
    }

    #[allow(clippy::cast_possible_truncation)] // tags are the low byte
    fn insert<const ENTRIES: usize>(&mut self, p: usize, hash: u32) {
        let row = (hash >> 8) as usize * ENTRIES;
        let slot = row + self.next_slot::<ENTRIES>(row);
        self.tags[slot] = hash as u8;
        self.positions[slot] = p as u32;
    }

    /// Inserts the positions before `target`. Past a long match, only
    /// those near its ends are.
    fn update<const MLS: u32, const ENTRIES: usize>(&mut self, data: &[u8], target: usize) {
        let mut p = self.next_insert;
        if target.saturating_sub(p) > 384 {
            for q in p..p + 96 {
                let h = self.cached_hash::<MLS>(data, q);
                self.insert::<ENTRIES>(q, h);
            }
            p = target - 32;
            self.fill_cache::<MLS>(data, p, target + 1);
        }
        for q in p..target {
            let h = self.cached_hash::<MLS>(data, q);
            self.insert::<ENTRIES>(q, h);
        }
        self.next_insert = target;
    }

    /// The longest match at `ip` among the newest positions of its row
    /// whose tags match, inserting `ip` and the positions before it.
    #[allow(clippy::cast_possible_truncation)] // tags are the low byte
    fn search<const MLS: u32, const ENTRIES: usize>(
        &mut self,
        data: &[u8],
        ip: usize,
        end: usize,
        window: usize,
    ) -> Found {
        let hash = if self.skipping {
            self.next_insert = ip;
            self.hash::<MLS>(data, ip)
        } else {
            self.update::<MLS, ENTRIES>(data, ip);
            self.cached_hash::<MLS>(data, ip)
        };
        let row = (hash >> 8) as usize * ENTRIES;
        let tag = hash as u8;
        let Some(tags) = self.tags[row..].first_chunk::<ENTRIES>() else {
            return Found {
                len: 0,
                offset: None,
            };
        };
        let head = usize::from(tags[0]) % ENTRIES;
        let mut matches = newest_first(tag_mask(tags, tag), head, ENTRIES);

        let low = ip.saturating_sub(window);
        let mut n = 0;
        while matches != 0 && n < self.attempts {
            let slot = (head + matches.trailing_zeros() as usize) % ENTRIES;
            matches &= matches - 1;
            if slot == 0 {
                continue;
            }
            let candidate = self.positions[row + slot];
            if (candidate as usize) < low {
                break;
            }
            self.candidates[n] = candidate;
            n += 1;
        }
        let slot = row + self.next_slot::<ENTRIES>(row);
        self.tags[slot] = tag;
        self.positions[slot] = self.next_insert as u32;
        self.next_insert += 1;

        let mut best = Found {
            len: 3,
            offset: None,
        };
        for &candidate in &self.candidates[..n] {
            let candidate = candidate as usize;
            // Only a match longer than the best yet can end the same.
            if load_u32(data, candidate + best.len - 3) == load_u32(data, ip + best.len - 3) {
                let len = common_len(data, ip, candidate, end - ip);
                if len > best.len {
                    best = Found {
                        len,
                        offset: Some(ip - candidate),
                    };
                    if ip + len == end {
                        break;
                    }
                }
            }
        }
        if best.offset.is_none() {
            best.len = 0;
        }
        best
    }

    /// The match for the last offset at `ip`, if there's one.
    fn rep(data: &[u8], ip: usize, end: usize, window: usize, rep: usize) -> Option<Found> {
        (reaches(rep, ip, window) && load_u32(data, ip - rep) == load_u32(data, ip)).then(|| {
            Found {
                len: 4 + common_len(data, ip + 4, ip + 4 - rep, end - ip - 4),
                offset: None,
            }
        })
    }

    /// Finds the sequences of `data[start..end]`, `data[..start]` being
    /// history.
    pub(super) fn find(
        &mut self,
        data: &[u8],
        start: usize,
        end: usize,
        window: usize,
        store: &mut SeqStore,
    ) {
        let data = &data[..end];
        match (self.mls, self.entries_log) {
            (4, 4) => self.find_with::<4, 16>(data, start, window, store),
            (4, 5) => self.find_with::<4, 32>(data, start, window, store),
            (4, _) => self.find_with::<4, 64>(data, start, window, store),
            (5, 4) => self.find_with::<5, 16>(data, start, window, store),
            (5, 5) => self.find_with::<5, 32>(data, start, window, store),
            (5, _) => self.find_with::<5, 64>(data, start, window, store),
            (_, 4) => self.find_with::<6, 16>(data, start, window, store),
            (_, 5) => self.find_with::<6, 32>(data, start, window, store),
            _ => self.find_with::<6, 64>(data, start, window, store),
        }
    }

    fn find_with<const MLS: u32, const ENTRIES: usize>(
        &mut self,
        data: &[u8],
        start: usize,
        window: usize,
        store: &mut SeqStore,
    ) {
        let end = data.len();
        // Searches hash `CACHE` positions ahead.
        let Some(limit) = end.checked_sub(HASH_READ + CACHE) else {
            return;
        };
        let [mut rep0, mut rep1] = self.reps;
        let mut anchor = start;
        let mut ip = start + usize::from(start == 0);
        self.skipping = false;
        self.fill_cache::<MLS>(data, self.next_insert, limit);
        while ip < limit {
            let mut best = Found {
                len: 0,
                offset: None,
            };
            let mut at = ip + 1;
            if let Some(found) = Self::rep(data, ip + 1, end, window, rep0) {
                best = found;
            }
            if self.lazy > 0 || best.len == 0 {
                let found = self.search::<MLS, ENTRIES>(data, ip, end, window);
                if found.len > best.len {
                    best = found;
                    at = ip;
                }
            }
            if best.len < 4 {
                let step = ((ip - anchor) >> 8) + 1;
                ip += step;
                self.skipping = step > 8;
                continue;
            }

            // Try the next positions for a better match.
            if self.lazy > 0 {
                'next: while ip < limit {
                    for depth in 1..=self.lazy {
                        if depth > 1 && ip >= limit {
                            break;
                        }
                        ip += 1;
                        let rep_per_byte = if depth == 1 { 3 } else { 4 };
                        if let Some(found) = Self::rep(data, ip, end, window, rep0)
                            && found.gain(rep_per_byte) > best.gain(rep_per_byte) + 1
                        {
                            best = found;
                            at = ip;
                        }
                        let found = self.search::<MLS, ENTRIES>(data, ip, end, window);
                        let bonus = if depth == 1 { 4 } else { 7 };
                        if found.len >= 4 && found.gain(4) > best.gain(4) + bonus {
                            best = found;
                            at = ip;
                            continue 'next;
                        }
                    }
                    break;
                }
            }

            let offset = match best.offset {
                Some(offset) => {
                    while at > anchor && at > offset && data[at - 1] == data[at - 1 - offset] {
                        at -= 1;
                        best.len += 1;
                    }
                    rep1 = rep0;
                    rep0 = offset;
                    offset
                }
                None => rep0,
            };
            store.push(anchor, at, offset, best.len);
            ip = at + best.len;
            anchor = ip;
            if self.skipping {
                self.skipping = false;
                self.fill_cache::<MLS>(data, self.next_insert, limit);
            }

            while ip <= limit
                && let Some(found) = Self::rep(data, ip, end, window, rep1)
            {
                core::mem::swap(&mut rep0, &mut rep1);
                store.push(ip, ip, rep0, found.len);
                ip += found.len;
                anchor = ip;
            }
        }
        self.reps = [rep0, rep1];
    }
}

/// Which of a row's tags are `tag`, a bit each. Compiles to SIMD
/// compares.
fn tag_mask<const ENTRIES: usize>(tags: &[u8; ENTRIES], tag: u8) -> u64 {
    let mut mask = 0;
    for (i, chunk) in tags.as_chunks::<16>().0.iter().enumerate() {
        let mut bits = 0u16;
        for (j, &t) in chunk.iter().enumerate() {
            bits |= u16::from(t == tag) << j;
        }
        mask |= u64::from(bits) << (16 * i);
    }
    mask
}

/// `mask` of a row of `entries` rotated so bit 0 is its `head` slot.
#[allow(clippy::cast_possible_truncation)] // < 64
const fn newest_first(mask: u64, head: usize, entries: usize) -> u64 {
    if entries == 64 {
        mask.rotate_right(head as u32)
    } else {
        (mask >> head | mask << (entries - head)) & ((1 << entries) - 1)
    }
}
