//! Stream and meta-block headers (RFC 7932 §9.1, §9.2).

use alloc::vec::Vec;

use super::bitreader::BitReader;
use super::huffman::{Tables, read_code, read_code_as};
use crate::Error;
use crate::tables::{
    BLOCK_LEN_BASE, BLOCK_LEN_EXTRA, CELL_COPY, CELL_INSERT, COPY_EXTRA, INSERT_EXTRA,
    NUM_BLOCK_LEN_SYMS, NUM_COMMAND_SYMS,
};

/// Reads the stream header. Returns the window size.
pub(super) const fn read_window(br: &mut BitReader<'_>) -> Result<usize, Error> {
    let wbits = if br.bits(1) == 0 {
        16
    } else {
        match br.bits(3) {
            0 => match br.bits(3) {
                0 => 17,
                1 => return Err(Error::InvalidHeader),
                n => 8 + n,
            },
            n => 17 + n,
        }
    };
    Ok((1 << wbits) - 16)
}

/// What a meta-block header announces.
#[derive(Clone, Copy, Debug)]
pub(super) enum MetaHeader {
    /// The end of the stream.
    LastEmpty,
    /// Bytes to skip, from the next byte boundary.
    Metadata { len: usize, last: bool },
    /// Bytes to copy, from the next byte boundary.
    Uncompressed { len: usize },
    /// A meta-block of `len` bytes, whose codes follow.
    Compressed { len: usize, last: bool },
}

/// Reads a meta-block header up to its block type counts.
pub(super) fn read_meta_header(br: &mut BitReader<'_>) -> Result<MetaHeader, Error> {
    br.refill();
    let last = br.bits(1) == 1;
    if last && br.bits(1) == 1 {
        return Ok(MetaHeader::LastEmpty);
    }
    let nibbles = match br.bits(2) {
        3 => 0,
        n => n + 4,
    };
    if nibbles == 0 {
        if br.bits(1) != 0 {
            return Err(Error::InvalidHeader);
        }
        let bytes = br.bits(2);
        let len = if bytes == 0 {
            0
        } else {
            let value = br.bits(8 * bytes);
            if bytes > 1 && value >> (8 * bytes - 8) == 0 {
                return Err(Error::InvalidHeader);
            }
            value as usize + 1
        };
        return Ok(MetaHeader::Metadata { len, last });
    }
    let value = br.bits(4 * nibbles);
    if nibbles > 4 && value >> (4 * nibbles - 4) == 0 {
        return Err(Error::InvalidHeader);
    }
    let len = value as usize + 1;
    if !last && br.bits(1) == 1 {
        return Ok(MetaHeader::Uncompressed { len });
    }
    Ok(MetaHeader::Compressed { len, last })
}

/// A number from 1 to 256 in the variable-length code of block type and
/// tree counts.
fn read_count(br: &mut BitReader<'_>) -> u32 {
    br.refill();
    if br.bits(1) == 0 {
        return 1;
    }
    match br.bits(3) {
        0 => 2,
        n => (1 << n) + br.bits(n) + 1,
    }
}

/// A category of symbols with its own block types: literals,
/// insert-and-copy lengths or distances.
#[derive(Clone, Copy, Default)]
pub(super) struct Switch {
    pub(super) types: u32,
    type_code: usize,
    len_code: usize,
}

pub(super) const LITERAL: usize = 0;
pub(super) const COMMAND: usize = 1;
pub(super) const DISTANCE: usize = 2;

/// A block category's current block.
#[derive(Clone, Copy)]
pub(super) struct Block {
    pub(super) kind: u32,
    prev: u32,
    /// Symbols left in the block.
    pub(super) left: u32,
}

impl Block {
    /// A category with one type: its block never ends within a meta-block.
    pub(super) const ENDLESS: Self = Self {
        kind: 0,
        prev: 1,
        left: u32::MAX,
    };
}

/// A distance code past the short and direct ones: the distance with
/// zero extra bits.
#[derive(Clone, Copy, Default)]
pub(super) struct DistCode {
    pub(super) base: u32,
}

/// What distance symbol `symbol` with `extra` extra bits decodes to: both,
/// so the extra bits can be read without another lookup.
const fn dist_value(symbol: u32, extra: u32) -> u32 {
    symbol | extra << 10
}

/// What each insert-and-copy symbol decodes to: the symbol, and its insert
/// and copy lengths' extra bit counts, so those can be read without
/// another lookup.
#[allow(clippy::cast_possible_truncation)] // < 704
pub(super) static COMMAND_VALUES: [u32; NUM_COMMAND_SYMS] = {
    let mut values = [0; NUM_COMMAND_SYMS];
    let mut symbol = 0;
    while symbol < NUM_COMMAND_SYMS {
        let cell = symbol >> 6;
        let insert = CELL_INSERT[cell] as usize + ((symbol >> 3) & 7);
        let copy = CELL_COPY[cell] as usize + (symbol & 7);
        values[symbol] =
            symbol as u32 | (INSERT_EXTRA[insert] as u32) << 10 | (COPY_EXTRA[copy] as u32) << 15;
        symbol += 1;
    }
    values
};

/// The codes and context maps of a meta-block.
#[derive(Default)]
pub(super) struct MetaBlock {
    pub(super) tables: Tables,
    pub(super) switches: [Switch; 3],
    pub(super) npostfix: u32,
    pub(super) ndirect: u32,
    /// Codes from `16 + ndirect` on.
    pub(super) dist_codes: Vec<DistCode>,
    /// What each distance symbol decodes to: see [`dist_value`].
    dist_values: Vec<u32>,
    /// Each literal block type's context mode.
    pub(super) modes: Vec<u8>,
    /// 64 entries per literal block type and 4 per distance block type:
    /// the indices of their trees.
    pub(super) literal_map: Vec<u8>,
    /// For each literal block type and context, its tree's code.
    pub(super) literal_tables: Vec<u32>,
    /// For each literal block type, the code all its contexts use, if they
    /// use one.
    pub(super) literal_single: Vec<Option<usize>>,
    pub(super) distance_map: Vec<u8>,
    /// Each tree's code in `tables`.
    pub(super) literal_trees: Vec<usize>,
    pub(super) command_trees: Vec<usize>,
    pub(super) distance_trees: Vec<usize>,
}

impl MetaBlock {
    /// Reads the rest of a compressed meta-block's header. Returns each
    /// category's first block.
    #[allow(clippy::cast_possible_truncation)] // tree indices < 256
    pub(super) fn read(&mut self, br: &mut BitReader<'_>) -> Result<[Block; 3], Error> {
        self.tables.clear();
        let mut blocks = [Block::ENDLESS; 3];
        for (switch, block) in self.switches.iter_mut().zip(&mut blocks) {
            switch.types = read_count(br);
            if switch.types >= 2 {
                switch.type_code = read_code(br, switch.types as usize + 2, &mut self.tables)?;
                switch.len_code = read_code(br, NUM_BLOCK_LEN_SYMS, &mut self.tables)?;
                *block = Block {
                    kind: 0,
                    prev: 1,
                    left: read_block_len(br, &self.tables, switch.len_code),
                };
            }
        }

        br.refill();
        self.npostfix = br.bits(2);
        self.ndirect = br.bits(4) << self.npostfix;
        let alphabet = 16 + self.ndirect as usize + (48 << self.npostfix);
        self.dist_codes.clear();
        self.dist_values.clear();
        self.dist_values
            .extend((0..16 + self.ndirect).map(|s| dist_value(s, 0)));
        for code in 0..alphabet - 16 - self.ndirect as usize {
            let code = code as u32;
            let extra = 1 + (code >> (self.npostfix + 1));
            let hcode = code >> self.npostfix;
            let lcode = code & ((1 << self.npostfix) - 1);
            let offset = ((2 + (hcode & 1)) << extra) - 4;
            self.dist_codes.push(DistCode {
                base: (offset << self.npostfix) + lcode + self.ndirect + 1,
            });
            self.dist_values
                .push(dist_value(16 + self.ndirect + code, extra));
        }

        let literal_types = self.switches[LITERAL].types as usize;
        self.modes.clear();
        for _ in 0..literal_types {
            br.refill();
            self.modes.push(br.bits(2) as u8);
        }
        let literal_count = read_context_map(
            br,
            64 * literal_types,
            &mut self.literal_map,
            &mut self.tables,
        )?;
        let distance_types = self.switches[DISTANCE].types as usize;
        let distance_count = read_context_map(
            br,
            4 * distance_types,
            &mut self.distance_map,
            &mut self.tables,
        )?;

        read_codes(
            br,
            literal_count,
            256,
            &mut self.literal_trees,
            &mut self.tables,
            None,
        )?;
        self.literal_tables.clear();
        self.literal_tables.extend(
            self.literal_map
                .iter()
                .map(|&t| self.literal_trees[usize::from(t)] as u32),
        );
        self.literal_single.clear();
        for contexts in self.literal_map.as_chunks::<64>().0 {
            let single = contexts.iter().all(|&t| t == contexts[0]);
            self.literal_single
                .push(single.then(|| self.literal_trees[usize::from(contexts[0])]));
        }
        let command_count = self.switches[COMMAND].types as usize;
        read_codes(
            br,
            command_count,
            NUM_COMMAND_SYMS,
            &mut self.command_trees,
            &mut self.tables,
            Some(&COMMAND_VALUES),
        )?;
        read_codes(
            br,
            distance_count,
            alphabet,
            &mut self.distance_trees,
            &mut self.tables,
            Some(&self.dist_values),
        )?;
        Ok(blocks)
    }

    /// Switches `category` to its next block type and reads the block's
    /// length.
    ///
    /// Takes and returns the reader by value, so a caller's reader never
    /// has its address taken and stays in registers.
    #[cold]
    #[inline(never)]
    pub(super) fn switch<'a>(
        &self,
        category: usize,
        block: &mut Block,
        mut br: BitReader<'a>,
    ) -> BitReader<'a> {
        let switch = self.switches[category];
        br.refill();
        #[allow(clippy::cast_possible_truncation)] // < 258
        let kind = match self.tables.decode(switch.type_code, &mut br) as u32 {
            0 => block.prev,
            1 => (block.kind + 1) % switch.types,
            n => n - 2,
        };
        block.prev = block.kind;
        block.kind = kind;
        block.left = read_block_len(&mut br, &self.tables, switch.len_code);
        br
    }
}

fn read_block_len(br: &mut BitReader<'_>, tables: &Tables, code: usize) -> u32 {
    br.refill();
    let code = tables.decode(code, br);
    br.refill();
    BLOCK_LEN_BASE[code] + br.bits(u32::from(BLOCK_LEN_EXTRA[code]))
}

/// Reads `count` prefix codes over `alphabet` into `starts`.
fn read_codes(
    br: &mut BitReader<'_>,
    count: usize,
    alphabet: usize,
    starts: &mut Vec<usize>,
    tables: &mut Tables,
    values: Option<&[u32]>,
) -> Result<(), Error> {
    starts.clear();
    for _ in 0..count {
        starts.push(read_code_as(br, alphabet, tables, values)?);
    }
    Ok(())
}

/// Reads a tree count and a context map of `len` entries into `map`
/// (§7.3). Returns the tree count.
#[allow(clippy::cast_possible_truncation)] // tree indices < 256
fn read_context_map(
    br: &mut BitReader<'_>,
    len: usize,
    map: &mut Vec<u8>,
    tables: &mut Tables,
) -> Result<usize, Error> {
    map.clear();
    map.resize(len, 0);
    let trees = read_count(br) as usize;
    if trees < 2 {
        return Ok(trees);
    }
    br.refill();
    let rle_max = if br.bits(1) == 1 {
        br.bits(4) as usize + 1
    } else {
        0
    };
    let start = read_code(br, trees + rle_max, tables)?;
    let mut i = 0;
    while i < len {
        br.refill();
        match tables.decode(start, br) {
            0 => i += 1,
            symbol if symbol <= rle_max => {
                let run = (1 << symbol) + br.bits(symbol as u32) as usize;
                if i + run > len {
                    return Err(Error::InvalidPrefixCode);
                }
                i += run;
            }
            symbol => {
                map[i] = (symbol - rle_max) as u8;
                i += 1;
            }
        }
    }
    br.refill();
    if br.bits(1) == 1 {
        inverse_move_to_front(map);
    }
    Ok(trees)
}

#[allow(clippy::cast_possible_truncation)] // < 256
fn inverse_move_to_front(values: &mut [u8]) {
    let mut mtf: [u8; 256] = core::array::from_fn(|i| i as u8);
    for v in values {
        let index = usize::from(*v);
        let value = mtf[index];
        *v = value;
        mtf.copy_within(..index, 1);
        mtf[0] = value;
    }
}
