//! The fast match finders: one hash table (zstd's `fast`), or a long and a
//! short one (`dfast`).

use alloc::boxed::Box;

use super::lz::{HASH_READ, SeqStore, common_len, hash, load_u32, load_u64, pays, shift, table};

/// One hash table of the last position each `mls`-byte prefix was seen at.
pub(super) struct Fast {
    table: Box<[u32]>,
    bits: u32,
    mls: u32,
    reps: [usize; 2],
}

impl Fast {
    pub(super) fn new(hash_log: u32, min_match: u32) -> Self {
        Self {
            table: table(hash_log),
            bits: hash_log,
            mls: min_match.clamp(4, 7),
            reps: [1, 4],
        }
    }

    pub(super) fn reset(&mut self) {
        self.table.fill(0);
        self.reps = [1, 4];
    }

    pub(super) fn shift(&mut self, by: u32) {
        shift(&mut self.table, by);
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
        match self.mls {
            4 => self.find_mls::<4>(data, start, window, store),
            5 => self.find_mls::<5>(data, start, window, store),
            6 => self.find_mls::<6>(data, start, window, store),
            _ => self.find_mls::<7>(data, start, window, store),
        }
    }

    /// libzstd's pipelined loop: the next position is hashed and looked up
    /// while the current one is checked, and the repeat offset is tried two
    /// positions ahead.
    #[allow(clippy::cast_possible_truncation)] // positions are < 2^32
    fn find_mls<const MLS: u32>(
        &mut self,
        data: &[u8],
        start: usize,
        window: usize,
        store: &mut SeqStore,
    ) {
        let end = data.len();
        let limit = end.saturating_sub(HASH_READ);
        let low = end.saturating_sub(window);
        let table = &mut *self.table;
        let Some(mask) = table.len().checked_sub(1) else {
            return;
        };
        let bits = self.bits;
        let hash_of = |word: u64| hash(word, MLS, bits) & mask;
        let hash_at = |p: usize| hash_of(load_u64(data, p));

        let mut ip0 = start + usize::from(start == 0);
        let max_rep = ip0.min(window);
        // 0 marks a repeat offset that can't be used yet.
        let [mut rep0, mut rep1] = self.reps.map(|r| if r <= max_rep { r } else { 0 });
        let mut anchor = start;
        'search: loop {
            // Each round checks `a` and `a + 1` against the table, and `b`
            // against `rep0`.
            let mut a = ip0;
            let mut step = 2;
            let mut b = a + step;
            let mut next_step = a + 128;
            if b + 1 >= limit {
                break;
            }
            let (mut word_a, mut word_a1) = (load_u64(data, a), load_u64(data, a + 1));
            let (mut h_a, mut h_a1) = (hash_of(word_a), hash_of(word_a1));
            let mut cand = table[h_a] as usize;
            // `current` is the last position written to the table.
            let (current, at, mut matched, mut len, is_rep) = loop {
                let word_b = load_u64(data, b);
                let rep_word = load_u32(data, b - rep0);
                table[h_a] = a as u32;
                if word_b as u32 == rep_word && rep0 > 0 {
                    table[h_a1] = (a + 1) as u32;
                    let matched = b - rep0;
                    let back = usize::from(data[b - 1] == data[matched - 1]);
                    break (a, b - back, matched - back, 4 + back, true);
                }
                if cand >= low && load_u32(data, cand) == word_a as u32 {
                    table[h_a1] = (a + 1) as u32;
                    break (a, a, cand, 4, false);
                }
                cand = table[h_a1] as usize;
                let h_b = hash_of(word_b);
                table[h_a1] = (a + 1) as u32;
                if cand >= low && load_u32(data, cand) == word_a1 as u32 {
                    // Searching resumes at least 4 past `a + 1`.
                    if step <= 4 {
                        table[h_b] = b as u32;
                    }
                    break (a + 1, a + 1, cand, 4, false);
                }
                cand = table[h_b] as usize;
                let word_next = load_u64(data, b + 1);
                (a, word_a, word_a1, h_a, h_a1) = (b, word_b, word_next, h_b, hash_of(word_next));
                b = a + step;
                if b >= next_step {
                    step += 1;
                    next_step += 128;
                }
                if b + 1 >= limit {
                    break 'search;
                }
            };
            ip0 = at;
            if !is_rep {
                rep1 = rep0;
                rep0 = ip0 - matched;
                while ip0 > anchor && matched > low && data[ip0 - 1] == data[matched - 1] {
                    ip0 -= 1;
                    matched -= 1;
                    len += 1;
                }
            }
            let at = ip0;
            len += common_len(data, at + len, matched + len, end - at - len);
            store.push(anchor, at, at - matched, len);
            ip0 = at + len;
            anchor = ip0;

            if ip0 <= limit {
                for p in [current + 2, ip0 - 2] {
                    table[hash_at(p)] = p as u32;
                }
                while rep1 > 0 && ip0 <= limit && load_u32(data, ip0 - rep1) == load_u32(data, ip0)
                {
                    let len = 4 + common_len(data, ip0 + 4, ip0 + 4 - rep1, end - ip0 - 4);
                    core::mem::swap(&mut rep0, &mut rep1);
                    table[hash_at(ip0)] = ip0 as u32;
                    store.push(ip0, ip0, rep0, len);
                    ip0 += len;
                    anchor = ip0;
                }
            }
        }
        self.reps = [rep0, rep1];
    }
}

/// A table of 8-byte prefixes for long matches, and one of `mls`-byte
/// prefixes for the rest.
pub(super) struct Double {
    long: Box<[u32]>,
    short: Box<[u32]>,
    long_bits: u32,
    short_bits: u32,
    mls: u32,
    reps: [usize; 2],
}

impl Double {
    pub(super) fn new(hash_log: u32, chain_log: u32, min_match: u32) -> Self {
        Self {
            long: table(hash_log),
            short: table(chain_log),
            long_bits: hash_log,
            short_bits: chain_log,
            mls: min_match.clamp(4, 7),
            reps: [1, 4],
        }
    }

    pub(super) fn reset(&mut self) {
        self.long.fill(0);
        self.short.fill(0);
        self.reps = [1, 4];
    }

    pub(super) fn shift(&mut self, by: u32) {
        shift(&mut self.long, by);
        shift(&mut self.short, by);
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
        match self.mls {
            4 => self.find_mls::<4>(data, start, window, store),
            5 => self.find_mls::<5>(data, start, window, store),
            6 => self.find_mls::<6>(data, start, window, store),
            _ => self.find_mls::<7>(data, start, window, store),
        }
    }

    /// libzstd's loop: the next position's long hash and candidate are
    /// looked up while the current one is checked.
    #[allow(clippy::cast_possible_truncation)] // positions are < 2^32
    fn find_mls<const MLS: u32>(
        &mut self,
        data: &[u8],
        start: usize,
        window: usize,
        store: &mut SeqStore,
    ) {
        let end = data.len();
        let limit = end.saturating_sub(HASH_READ);
        let low = end.saturating_sub(window);
        let (long, short) = (&mut *self.long, &mut *self.short);
        let (Some(long_mask), Some(short_mask)) =
            (long.len().checked_sub(1), short.len().checked_sub(1))
        else {
            return;
        };
        let (long_bits, short_bits) = (self.long_bits, self.short_bits);
        let hash_long = |word: u64| hash(word, 8, long_bits) & long_mask;
        let hash_short = |word: u64| hash(word, MLS, short_bits) & short_mask;

        let mut ip = start + usize::from(start == 0);
        let max_rep = ip.min(window);
        // 0 marks a repeat offset that can't be used yet.
        let [mut rep0, mut rep1] = self.reps.map(|r| if r <= max_rep { r } else { 0 });
        let mut anchor = start;
        'search: loop {
            let mut step = 1;
            let mut next_step = ip + 256;
            let mut ip1 = ip + 1;
            if ip1 > limit {
                break;
            }
            let mut word = load_u64(data, ip);
            let mut h_long = hash_long(word);
            let mut cand_long = long[h_long] as usize;
            // `current` is the last position written to the tables.
            let current = loop {
                let h_short = hash_short(word);
                let cand_short = short[h_short] as usize;
                long[h_long] = ip as u32;
                short[h_short] = ip as u32;
                if (rep0 > 0) & (load_u32(data, ip + 1 - rep0) == (word >> 8) as u32) {
                    let len = 4 + common_len(data, ip + 5, ip + 5 - rep0, end - ip - 5);
                    store.push(anchor, ip + 1, rep0, len);
                    anchor = ip + 1 + len;
                    break ip;
                }
                let word1 = load_u64(data, ip1);
                let h_long1 = hash_long(word1);
                let len_long = (cand_long > low && load_u64(data, cand_long) == word)
                    .then(|| 8 + common_len(data, ip + 8, cand_long + 8, end - ip - 8));
                let cand_long1 = long[h_long1] as usize;
                let found = len_long.map(|len| (ip, cand_long, len)).or_else(|| {
                    if cand_short <= low || load_u32(data, cand_short) != word as u32 {
                        return None;
                    }
                    let len = 4 + common_len(data, ip + 4, cand_short + 4, end - ip - 4);
                    if cand_long1 > low && load_u64(data, cand_long1) == word1 {
                        let len1 = 8 + common_len(data, ip1 + 8, cand_long1 + 8, end - ip1 - 8);
                        if len1 > len {
                            return Some((ip1, cand_long1, len1));
                        }
                    }
                    Some((ip, cand_short, len))
                });
                if let Some((at, matched, len)) =
                    found.filter(|&(at, matched, len)| pays(len, at - matched))
                {
                    let back = back_len(data, at, matched, anchor, low);
                    let (at, matched, len) = (at - back, matched - back, len + back);
                    rep1 = rep0;
                    rep0 = at - matched;
                    // Searching resumes at least 4 past `ip`.
                    if step < 4 {
                        long[h_long1] = ip1 as u32;
                    }
                    store.push(anchor, at, rep0, len);
                    anchor = at + len;
                    break ip;
                }
                if ip1 >= next_step {
                    step += 1;
                    next_step += 256;
                }
                (ip, word, h_long, cand_long) = (ip1, word1, h_long1, cand_long1);
                ip1 += step;
                if ip1 > limit {
                    break 'search;
                }
            };
            ip = anchor;
            if ip <= limit {
                let word = load_u64(data, current + 2);
                long[hash_long(word)] = (current + 2) as u32;
                short[hash_short(word)] = (current + 2) as u32;
                long[hash_long(load_u64(data, ip - 2))] = (ip - 2) as u32;
                short[hash_short(load_u64(data, ip - 1))] = (ip - 1) as u32;
                while rep1 > 0 && ip <= limit && load_u32(data, ip - rep1) == load_u32(data, ip) {
                    let len = 4 + common_len(data, ip + 4, ip + 4 - rep1, end - ip - 4);
                    core::mem::swap(&mut rep0, &mut rep1);
                    let word = load_u64(data, ip);
                    long[hash_long(word)] = ip as u32;
                    short[hash_short(word)] = ip as u32;
                    store.push(ip, ip, rep0, len);
                    ip += len;
                    anchor = ip;
                }
            }
        }
        self.reps = [rep0, rep1];
    }
}

/// How many bytes the match of `data[at..]` with `data[matched..]` extends
/// back, staying above `anchor` and `low`.
const fn back_len(data: &[u8], at: usize, matched: usize, anchor: usize, low: usize) -> usize {
    let mut n = 0;
    while at - n > anchor && matched - n > low && data[at - n - 1] == data[matched - n - 1] {
        n += 1;
    }
    n
}
