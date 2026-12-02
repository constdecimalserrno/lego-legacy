//! Zero-crate RFC 1951 DEFLATE decompressor for `tools/tv-wasm` (ADR-0001).
//!
//! Decodes stored, fixed-Huffman, and dynamic-Huffman blocks into a caller-owned
//! output buffer with a hard byte budget so malformed streams cannot exhaust
//! WebAssembly linear memory.

/// Maximum Huffman code bit length allowed by RFC 1951.
const MAX_BITS: usize = 15;
/// Bit width of the primary LSB-first Huffman lookup table (covers all fixed
/// RFC 1951 codes and the vast majority of dynamic codes in one lookup).
const FAST_BITS: u32 = 9;
/// Number of entries in the primary Huffman lookup table (`2^FAST_BITS`).
const FAST_SIZE: usize = 1 << FAST_BITS;
/// Mask selecting the low `FAST_BITS` bits of the bit buffer.
const FAST_MASK: u64 = (FAST_SIZE as u64) - 1;
/// Maximum literal/length alphabet size in RFC 1951 (286 active + 2 fixed pad).
const MAX_SYMBOLS: usize = 288;
/// Maximum literal/length symbol count in a dynamic Huffman header (`HLIT + 257`).
const MAX_LITERAL_CODES: usize = 286;
/// Maximum distance symbol count in a dynamic Huffman header (`HDIST + 1`).
const MAX_DISTANCE_CODES: usize = 30;
/// Bit shift packing the code length into the upper bits of a `fast` table entry.
const FAST_LEN_SHIFT: u32 = 9;
/// Bit mask extracting the 9-bit symbol from a `fast` table entry.
const FAST_SYM_MASK: u16 = 0x01ff;

/// RFC 1951 base match lengths for symbols `257..=285`.
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

/// RFC 1951 extra-bit counts for length symbols `257..=285`.
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// RFC 1951 base back-reference distances for codes `0..=29`.
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

/// RFC 1951 extra-bit counts for distance codes `0..=29`.
const DISTANCE_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// RFC 1951 permutation order for the 19 code-length-alphabet lengths.
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Errors returned while inflating a raw RFC 1951 DEFLATE stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateError {
    /// The bitstream ended before the final block completed.
    Truncated,
    /// A block header specified the reserved block type `3`.
    BadBlockType(u8),
    /// A stored block's `LEN` and one's-complement `NLEN` disagreed.
    BadStoredLength,
    /// An invalid Huffman tree definition or undecodable code symbol.
    BadCode,
    /// A back-reference distance pointed before the start of decoded output.
    BadDistance {
        /// Requested backward distance in bytes.
        distance: usize,
        /// Number of bytes written to output so far.
        have: usize,
    },
    /// Decompressed output would exceed the caller-supplied byte limit.
    OutputLimitExceeded,
}

/// Reverse the low `bits` bits of `val` to convert an MSB-first canonical
/// Huffman code into the LSB-first bit order read from a DEFLATE stream.
const fn bit_reverse(mut val: u16, bits: u8) -> u16 {
    let mut rev = 0u16;
    let mut i = 0;
    while i < bits {
        rev = (rev << 1) | (val & 1);
        val >>= 1;
        i += 1;
    }
    rev
}

/// LSB-first buffered bit reader over an immutable byte slice.
struct BitReader<'a> {
    /// Source compressed byte slice.
    bytes: &'a [u8],
    /// Next unread byte offset in `bytes`.
    pos: usize,
    /// Low `bit_count` bits are buffered, LSB first.
    bit_buf: u64,
    /// Number of valid unread bits currently in `bit_buf`.
    bit_count: u32,
}

impl<'a> BitReader<'a> {
    /// Construct a reader starting at byte `0`, bit `0` of `bytes`.
    const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    /// Top up `bit_buf` to at least 57 bits (or until EOF).
    #[inline]
    fn fill(&mut self) {
        while self.bit_count <= 56 {
            let Some(&byte) = self.bytes.get(self.pos) else {
                break;
            };
            self.bit_buf |= u64::from(byte) << self.bit_count;
            self.bit_count += 8;
            self.pos += 1;
        }
    }

    /// Read `n` LSB-first bits (`0..=16`) as a `u32`, returning
    /// [`InflateError::Truncated`] if fewer than `n` bits remain.
    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, InflateError> {
        if n == 0 {
            return Ok(0);
        }
        if self.bit_count < n {
            self.fill();
            if self.bit_count < n {
                return Err(InflateError::Truncated);
            }
        }
        let mask = (1u64 << n) - 1;
        let value = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(value)
    }

    /// Discard padding bits up to the next byte boundary before a stored block.
    #[inline]
    fn align_to_byte(&mut self) {
        let rem = self.bit_count & 7;
        if rem != 0 {
            self.bit_buf >>= rem;
            self.bit_count -= rem;
        }
    }

    /// Return a byte-aligned slice of `len` bytes directly from the underlying
    /// input, rewinding any whole prefetched bytes from `bit_buf`.
    ///
    /// Callers must call [`Self::align_to_byte`] and read only whole bytes
    /// before invoking this method.
    fn take_aligned_bytes(&mut self, len: usize) -> Result<&'a [u8], InflateError> {
        let buffered_bytes = (self.bit_count / 8) as usize;
        // saturating_sub - `buffered_bytes` never exceeds `pos` after byte alignment.
        self.pos = self.pos.saturating_sub(buffered_bytes);
        self.bit_buf = 0;
        self.bit_count = 0;

        let end = self.pos.checked_add(len).ok_or(InflateError::Truncated)?;
        let chunk = self
            .bytes
            .get(self.pos..end)
            .ok_or(InflateError::Truncated)?;
        self.pos = end;
        Ok(chunk)
    }
}

/// Stack-allocated canonical Huffman tree with a 9-bit primary lookup table.
///
/// Requires zero heap allocations when decoding dynamic blocks and falls back
/// to an exact canonical bit-by-bit walk for 10..=15-bit codes or EOF edges.
struct Tree {
    /// Count of symbols at each code length `1..=15` (`counts[0] == 0`).
    counts: [u16; MAX_BITS + 1],
    /// Symbols sorted by code length then symbol index.
    symbols: [u16; MAX_SYMBOLS],
    /// Primary LSB-first lookup table: `(code_len << 9) | symbol`, or `0` for
    /// codes longer than [`FAST_BITS`] / invalid codes.
    fast: [u16; FAST_SIZE],
}

impl Tree {
    /// Populate `symbols` and the 9-bit `fast` lookup table from validated
    /// per-symbol code lengths (`lengths.len() <= MAX_SYMBOLS`, each
    /// `len <= MAX_BITS`) and their precomputed Kraft-valid `counts`
    /// (`counts[0] == 0`).
    const fn build_from_counts(lengths: &[u8], counts: [u16; MAX_BITS + 1]) -> Self {
        let mut offsets = [0u16; MAX_BITS + 1];
        let mut next_code = [0u16; MAX_BITS + 1];
        let mut code: u32 = 0;
        let mut bits = 1;
        while bits <= MAX_BITS {
            if bits < MAX_BITS {
                offsets[bits + 1] = offsets[bits] + counts[bits];
            }
            code = (code + counts[bits - 1] as u32) << 1;
            next_code[bits] = code as u16;
            bits += 1;
        }

        let mut symbols = [0u16; MAX_SYMBOLS];
        let mut fast = [0u16; FAST_SIZE];
        let mut sym = 0;
        while sym < lengths.len() {
            let len = lengths[sym];
            if len != 0 {
                let len_usize = len as usize;
                let off = offsets[len_usize] as usize;
                symbols[off] = sym as u16;
                offsets[len_usize] += 1;

                let canonical = next_code[len_usize];
                next_code[len_usize] = canonical.wrapping_add(1);
                if (len as u32) <= FAST_BITS {
                    let rev = bit_reverse(canonical, len) as usize;
                    let step = 1usize << len;
                    let entry = ((len as u16) << FAST_LEN_SHIFT) | (sym as u16);
                    let mut idx = rev;
                    while idx < FAST_SIZE {
                        fast[idx] = entry;
                        idx += step;
                    }
                }
            }
            sym += 1;
        }

        Self {
            counts,
            symbols,
            fast,
        }
    }

    /// Build a canonical Huffman tree from per-symbol code lengths (`0..=15`),
    /// rejecting over-subscribed trees or out-of-range lengths.
    fn from_lengths(lengths: &[u8]) -> Result<Self, InflateError> {
        if lengths.len() > MAX_SYMBOLS {
            return Err(InflateError::BadCode);
        }

        let mut counts = [0u16; MAX_BITS + 1];
        for &len in lengths {
            let slot = counts
                .get_mut(usize::from(len))
                .ok_or(InflateError::BadCode)?;
            *slot = slot.checked_add(1).ok_or(InflateError::BadCode)?;
        }
        counts[0] = 0;

        // Verify the Kraft inequality so over-subscribed trees fail immediately.
        let mut left: i32 = 1;
        for &count in &counts[1..=MAX_BITS] {
            left = (left << 1) - i32::from(count);
            if left < 0 {
                return Err(InflateError::BadCode);
            }
        }

        Ok(Self::build_from_counts(lengths, counts))
    }

    /// Build a compile-time RFC 1951 fixed Huffman tree from a fixed-size length
    /// array so fixed-Huffman blocks decode with zero setup cost.
    const fn from_fixed_lengths<const N: usize>(lengths: &[u8; N]) -> Self {
        let mut counts = [0u16; MAX_BITS + 1];
        let mut i = 0;
        while i < N {
            counts[lengths[i] as usize] += 1;
            i += 1;
        }
        counts[0] = 0;
        Self::build_from_counts(lengths, counts)
    }

    /// Decode one symbol from `bits`, using the 9-bit lookup table when
    /// sufficient bits are buffered and falling back to bit-by-bit walk
    /// otherwise.
    #[inline]
    fn decode(&self, bits: &mut BitReader<'_>) -> Result<u16, InflateError> {
        if bits.bit_count < FAST_BITS {
            bits.fill();
        }
        let entry = self.fast[(bits.bit_buf & FAST_MASK) as usize];
        let fast_len = u32::from(entry >> FAST_LEN_SHIFT);
        if fast_len != 0 && fast_len <= bits.bit_count {
            bits.bit_buf >>= fast_len;
            bits.bit_count -= fast_len;
            return Ok(entry & FAST_SYM_MASK);
        }
        self.decode_slow(bits)
    }

    /// Exact canonical bit-by-bit decoder handling 10..=15-bit codes and
    /// truncated EOF boundaries without over-consuming bits.
    fn decode_slow(&self, bits: &mut BitReader<'_>) -> Result<u16, InflateError> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for &count_u16 in &self.counts[1..=MAX_BITS] {
            code |= bits.read_bits(1)? as i32;
            let count = i32::from(count_u16);
            if code - count < first {
                let at =
                    usize::try_from(index + (code - first)).map_err(|_| InflateError::BadCode)?;
                return self.symbols.get(at).copied().ok_or(InflateError::BadCode);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(InflateError::BadCode)
    }
}

/// Precomputed RFC 1951 fixed literal/length Huffman tree (`BTYPE = 01`).
const FIXED_LIT_TREE: Tree = {
    let mut lengths = [0u8; MAX_SYMBOLS];
    let mut s = 0;
    while s <= 143 {
        lengths[s] = 8;
        s += 1;
    }
    while s <= 255 {
        lengths[s] = 9;
        s += 1;
    }
    while s <= 279 {
        lengths[s] = 7;
        s += 1;
    }
    while s < MAX_SYMBOLS {
        lengths[s] = 8;
        s += 1;
    }
    Tree::from_fixed_lengths(&lengths)
};

/// Precomputed RFC 1951 fixed 5-bit distance Huffman tree (`BTYPE = 01`).
const FIXED_DIST_TREE: Tree = Tree::from_fixed_lengths(&[5u8; MAX_DISTANCE_CODES]);

/// Parse dynamic literal/length and distance Huffman trees (`BTYPE = 10`).
fn read_dynamic_trees(bits: &mut BitReader<'_>) -> Result<(Tree, Tree), InflateError> {
    let literal_count = bits.read_bits(5)? as usize + 257;
    let distance_count = bits.read_bits(5)? as usize + 1;
    let code_count = bits.read_bits(4)? as usize + 4;
    if literal_count > MAX_LITERAL_CODES || distance_count > MAX_DISTANCE_CODES {
        return Err(InflateError::BadCode);
    }

    let mut code_lengths = [0u8; 19];
    for &order_idx in CODE_LENGTH_ORDER.iter().take(code_count) {
        code_lengths[order_idx] = bits.read_bits(3)? as u8;
    }
    let code_tree = Tree::from_lengths(&code_lengths)?;

    let total_codes = literal_count + distance_count;
    let mut lengths = [0u8; MAX_LITERAL_CODES + MAX_DISTANCE_CODES];
    let mut at = 0usize;
    while at < total_codes {
        let symbol = code_tree.decode(bits)?;
        match symbol {
            0..=15 => {
                lengths[at] = symbol as u8;
                at += 1;
            }
            16 => {
                let prev = at
                    .checked_sub(1)
                    .and_then(|idx| lengths.get(idx).copied())
                    .ok_or(InflateError::BadCode)?;
                let repeat = bits.read_bits(2)? as usize + 3;
                let end = at.checked_add(repeat).ok_or(InflateError::BadCode)?;
                if end > total_codes {
                    return Err(InflateError::BadCode);
                }
                if let Some(dst) = lengths.get_mut(at..end) {
                    dst.fill(prev);
                }
                at = end;
            }
            17 => {
                let repeat = bits.read_bits(3)? as usize + 3;
                let end = at.checked_add(repeat).ok_or(InflateError::BadCode)?;
                if end > total_codes {
                    return Err(InflateError::BadCode);
                }
                at = end;
            }
            18 => {
                let repeat = bits.read_bits(7)? as usize + 11;
                let end = at.checked_add(repeat).ok_or(InflateError::BadCode)?;
                if end > total_codes {
                    return Err(InflateError::BadCode);
                }
                at = end;
            }
            _ => return Err(InflateError::BadCode),
        }
    }

    let literals = Tree::from_lengths(lengths.get(..literal_count).ok_or(InflateError::BadCode)?)?;
    let distances = Tree::from_lengths(
        lengths
            .get(literal_count..total_codes)
            .ok_or(InflateError::BadCode)?,
    )?;
    Ok((literals, distances))
}

/// Inflate one Huffman-coded block into `out`, enforcing `max_out`.
fn inflate_huffman_block(
    bits: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    max_out: usize,
    literals: &Tree,
    distances: &Tree,
) -> Result<(), InflateError> {
    loop {
        let symbol = literals.decode(bits)?;
        match symbol {
            0..=255 => {
                if out.len() >= max_out {
                    return Err(InflateError::OutputLimitExceeded);
                }
                out.push(symbol as u8);
            }
            256 => return Ok(()),
            _ => {
                let len_idx = usize::from(symbol) - 257;
                let len_base = *LENGTH_BASE.get(len_idx).ok_or(InflateError::BadCode)?;
                let len_extra = *LENGTH_EXTRA.get(len_idx).ok_or(InflateError::BadCode)?;
                let length = usize::from(len_base) + bits.read_bits(len_extra)? as usize;

                let dist_idx = usize::from(distances.decode(bits)?);
                let dist_base = *DISTANCE_BASE.get(dist_idx).ok_or(InflateError::BadCode)?;
                let dist_extra = *DISTANCE_EXTRA.get(dist_idx).ok_or(InflateError::BadCode)?;
                let distance = usize::from(dist_base) + bits.read_bits(dist_extra)? as usize;

                if distance > out.len() {
                    return Err(InflateError::BadDistance {
                        distance,
                        have: out.len(),
                    });
                }
                let end_len = out
                    .len()
                    .checked_add(length)
                    .ok_or(InflateError::OutputLimitExceeded)?;
                if end_len > max_out {
                    return Err(InflateError::OutputLimitExceeded);
                }

                let from = out.len() - distance;
                if distance == 1 {
                    let fill = out.get(from).copied().ok_or(InflateError::BadCode)?;
                    out.resize(end_len, fill);
                } else if distance >= length {
                    out.extend_from_within(from..from + length);
                } else {
                    // Overlapping match: copy byte by byte so newly written bytes feed later reads.
                    for offset in 0..length {
                        let byte = out
                            .get(from + offset)
                            .copied()
                            .ok_or(InflateError::BadCode)?;
                        out.push(byte);
                    }
                }
            }
        }
    }
}

/// Decompress a raw RFC 1951 DEFLATE stream into `out`, clearing `out` first
/// and failing before writing past `max_out` bytes.
///
/// Reuses `out`'s existing capacity so repeated calls of the same frame size
/// perform zero heap allocations in steady state.
///
/// # Errors
/// Returns [`InflateError`] if `bytes` is truncated, malformed, or expands past
/// `max_out` bytes.
pub fn inflate_into(bytes: &[u8], out: &mut Vec<u8>, max_out: usize) -> Result<(), InflateError> {
    out.clear();
    let mut bits = BitReader::new(bytes);

    loop {
        let is_final = bits.read_bits(1)? == 1;
        let block_type = bits.read_bits(2)? as u8;
        match block_type {
            0 => {
                bits.align_to_byte();
                let len = bits.read_bits(16)? as usize;
                let complement = bits.read_bits(16)? as usize;
                if len != (!complement & 0xffff) {
                    return Err(InflateError::BadStoredLength);
                }
                let end_len = out
                    .len()
                    .checked_add(len)
                    .ok_or(InflateError::OutputLimitExceeded)?;
                if end_len > max_out {
                    return Err(InflateError::OutputLimitExceeded);
                }
                let chunk = bits.take_aligned_bytes(len)?;
                out.extend_from_slice(chunk);
            }
            1 => {
                inflate_huffman_block(&mut bits, out, max_out, &FIXED_LIT_TREE, &FIXED_DIST_TREE)?;
            }
            2 => {
                let (literals, distances) = read_dynamic_trees(&mut bits)?;
                inflate_huffman_block(&mut bits, out, max_out, &literals, &distances)?;
            }
            other => return Err(InflateError::BadBlockType(other)),
        }
        if is_final {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
fn inflate_bounded(bytes: &[u8], max_out: usize) -> Result<Vec<u8>, InflateError> {
    let mut out = Vec::new();
    inflate_into(bytes, &mut out, max_out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to write LSB-first bits when crafting synthetic RFC 1951 test streams.
    struct TestBitWriter {
        out: Vec<u8>,
        acc: u64,
        bits: u32,
    }

    impl TestBitWriter {
        const fn new() -> Self {
            Self {
                out: Vec::new(),
                acc: 0,
                bits: 0,
            }
        }

        fn write_bits(&mut self, val: u32, count: u32) {
            self.acc |= u64::from(val) << self.bits;
            self.bits += count;
            while self.bits >= 8 {
                self.out.push(self.acc as u8);
                self.acc >>= 8;
                self.bits -= 8;
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.bits > 0 {
                self.out.push(self.acc as u8);
            }
            self.out
        }
    }

    #[test]
    fn stored_blocks_single_and_multi_block_roundtrip() -> Result<(), InflateError> {
        let mut single = vec![0x01, 0x05, 0x00, 0xfa, 0xff];
        single.extend_from_slice(b"hello");
        assert_eq!(inflate_bounded(&single, 16)?, b"hello");

        let mut multi = vec![0x00, 0x04, 0x00, 0xfb, 0xff];
        multi.extend_from_slice(b"lego");
        multi.extend_from_slice(&[0x01, 0x06, 0x00, 0xf9, 0xff]);
        multi.extend_from_slice(b"legacy");
        assert_eq!(inflate_bounded(&multi, 16)?, b"legolegacy");
        Ok(())
    }

    #[test]
    fn stored_block_errors_and_output_cap_are_enforced() {
        let bad_nlen = [0x01, 0x05, 0x00, 0x00, 0x00, b'h'];
        assert_eq!(
            inflate_bounded(&bad_nlen, 16),
            Err(InflateError::BadStoredLength)
        );

        let mut capped = vec![0x01, 0x05, 0x00, 0xfa, 0xff];
        capped.extend_from_slice(b"hello");
        assert_eq!(
            inflate_bounded(&capped, 4),
            Err(InflateError::OutputLimitExceeded)
        );
        assert_eq!(inflate_bounded(&capped, 5), Ok(b"hello".to_vec()));

        assert_eq!(inflate_bounded(&[], 16), Err(InflateError::Truncated));
        assert_eq!(
            inflate_bounded(&[0x01, 0x05], 16),
            Err(InflateError::Truncated)
        );
        assert_eq!(
            inflate_bounded(&[0x07], 16),
            Err(InflateError::BadBlockType(3))
        );
    }

    #[test]
    fn reference_fixed_and_dynamic_huffman_vectors_inflate_bit_exact() -> Result<(), InflateError> {
        let vectors: [(&[u8], Vec<u8>); 3] = [
            (&[75, 76, 132, 2, 0], b"aaaaaaaaa".to_vec()),
            (
                &[
                    43, 201, 72, 85, 40, 202, 79, 206, 86, 40, 74, 204, 76, 73, 45, 42, 6, 211, 96,
                    145, 98, 29, 133, 196, 188, 20, 133, 18, 168, 2, 168, 76, 82, 98, 114, 54, 0,
                ],
                b"the rock raiders raid rocks, and the rocks raid back".to_vec(),
            ),
            (
                &[
                    11, 15, 119, 116, 97, 96, 100, 98, 102, 97, 101, 99, 231, 224, 228, 226, 230,
                    225, 229, 227, 23, 16, 20, 18, 22, 17, 21, 19, 151, 144, 148, 146, 150, 145,
                    149, 147, 87, 80, 84, 82, 86, 81, 85, 83, 215, 208, 212, 210, 214, 209, 213,
                    211, 55, 48, 52, 50, 54, 49, 53, 51, 183, 176, 180, 178, 182, 177, 181, 179,
                    119, 112, 116, 114, 118, 113, 117, 115, 247, 240, 244, 242, 246, 241, 245, 243,
                    15, 8, 12, 10, 14, 9, 13, 11, 143, 136, 140, 138, 142, 137, 141, 139, 79, 72,
                    76, 74, 78, 73, 77, 75, 207, 200, 204, 202, 206, 201, 205, 203, 47, 40, 44, 42,
                    46, 41, 45, 43, 175, 168, 172, 170, 174, 169, 173, 171, 111, 104, 108, 106,
                    110, 105, 109, 107, 239, 232, 236, 234, 238, 233, 237, 235, 159, 48, 113, 210,
                    228, 41, 83, 167, 77, 159, 49, 115, 214, 236, 57, 115, 231, 205, 95, 176, 112,
                    209, 226, 37, 75, 151, 45, 95, 177, 114, 213, 234, 53, 107, 215, 173, 223, 176,
                    113, 211, 230, 45, 91, 183, 109, 223, 177, 115, 215, 238, 61, 123, 247, 237,
                    63, 112, 240, 208, 225, 35, 71, 143, 29, 63, 113, 242, 212, 233, 51, 103, 207,
                    157, 191, 112, 241, 210, 229, 43, 87, 175, 93, 191, 113, 243, 214, 237, 59,
                    119, 239, 221, 127, 240, 240, 209, 227, 39, 79, 159, 61, 127, 241, 242, 213,
                    235, 55, 111, 223, 189, 255, 240, 241, 211, 231, 47, 95, 191, 125, 255, 241,
                    243, 215, 239, 63, 127, 255, 253, 15, 31, 13, 131, 209, 48, 24, 13, 131, 209,
                    48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13,
                    131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48,
                    24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131,
                    209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24,
                    13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 131, 209, 48, 24, 13, 3, 170,
                    134, 1, 0,
                ],
                (0..40)
                    .flat_map(|_| b"WWAD".iter().copied().chain(0..=255))
                    .collect(),
            ),
        ];

        let mut reusable = Vec::new();
        for (compressed, expected) in &vectors {
            inflate_into(compressed, &mut reusable, expected.len())?;
            assert_eq!(reusable, *expected);
            assert_eq!(
                inflate_into(compressed, &mut reusable, expected.len() - 1),
                Err(InflateError::OutputLimitExceeded)
            );
        }
        Ok(())
    }

    #[test]
    fn dynamic_block_with_11_bit_codes_exercises_slow_canonical_path() -> Result<(), InflateError> {
        // Construct a canonical Huffman tree with depths 1..=11:
        // symbols 0..10 have lengths 1..=10, and symbols 10 and 256 (EOB) have length 11.
        // Kraft sum = 1/2 + 1/4 + ... + 1/1024 + 2/2048 = 1.0 (complete tree).
        let mut lit_lengths = [0u8; 257];
        for (i, slot) in lit_lengths.iter_mut().enumerate().take(10) {
            *slot = (i + 1) as u8;
        }
        lit_lengths[10] = 11;
        lit_lengths[256] = 11;

        let tree = Tree::from_lengths(&lit_lengths)?;
        // Verify symbols 10 (code 0b11111111110) and 256 (code 0b11111111111) decode via slow path.
        let mut bw = TestBitWriter::new();
        // Symbol 10: 11-bit MSB 0b111_1111_1110 -> LSB-first bits: 1,1,1,1,1,1,1,1,1,1,0
        bw.write_bits(u32::from(bit_reverse(0b111_1111_1110, 11)), 11);
        // Symbol 0: 1-bit MSB 0b0
        bw.write_bits(0, 1);
        // Symbol 256 (EOB): 11-bit MSB 0b111_1111_1111
        bw.write_bits(0b111_1111_1111, 11);
        let stream = bw.finish();

        let mut reader = BitReader::new(&stream);
        assert_eq!(tree.decode(&mut reader)?, 10);
        assert_eq!(tree.decode(&mut reader)?, 0);
        assert_eq!(tree.decode(&mut reader)?, 256);

        // Over-subscribed tree (three 1-bit codes) must be rejected cleanly.
        assert_eq!(
            Tree::from_lengths(&[1, 1, 1]).err(),
            Some(InflateError::BadCode)
        );
        Ok(())
    }

    #[test]
    fn bad_distance_and_truncated_huffman_streams_fail_cleanly() {
        let mut bw = TestBitWriter::new();
        // BFINAL=1, BTYPE=01 (fixed Huffman).
        bw.write_bits(0b011, 3);
        // Length symbol 257 (length 3): 7-bit canonical code 0b000_0001 -> reversed 0b100_0000.
        bw.write_bits(u32::from(bit_reverse(0b000_0001, 7)), 7);
        // Distance code 0 (distance 1): 5-bit code 0b0_0000.
        bw.write_bits(0, 5);
        let bad_dist = bw.finish();
        assert_eq!(
            inflate_bounded(&bad_dist, 64),
            Err(InflateError::BadDistance {
                distance: 1,
                have: 0
            })
        );

        assert_eq!(inflate_bounded(&[0x03], 64), Err(InflateError::Truncated));

        // Invalid dynamic header with HLIT > 286 (HLIT raw bits = 31 -> 288).
        let mut bad_hlit = TestBitWriter::new();
        bad_hlit.write_bits(0b101, 3); // BFINAL=1, BTYPE=10
        bad_hlit.write_bits(31, 5); // literal_count = 288 > 286
        bad_hlit.write_bits(0, 5);
        bad_hlit.write_bits(0, 4);
        assert_eq!(
            inflate_bounded(&bad_hlit.finish(), 64),
            Err(InflateError::BadCode)
        );
    }

    #[test]
    fn mixed_fixed_huffman_then_stored_block_rewinds_bit_buffer_cleanly() -> Result<(), InflateError>
    {
        let mut bw = TestBitWriter::new();
        // Block 1: BFINAL=0, BTYPE=01 (fixed Huffman), literal 'A' (65 -> 8-bit 0x30+65 = 0x71), EOB (256 -> 7-bit 0).
        // Total bits so far: 3 + 8 + 7 = 18 bits (not byte-aligned!).
        bw.write_bits(0b010, 3);
        bw.write_bits(u32::from(bit_reverse(0x0030 + u16::from(b'A'), 8)), 8);
        bw.write_bits(0, 7);
        // Block 2: BFINAL=0, BTYPE=00 (stored), 3 bits -> 21 bits total, pad 3 bits to byte 3.
        bw.write_bits(0b000, 3);
        bw.write_bits(0, 3);
        // Stored LEN=4, NLEN=!4, payload="LEGO"
        bw.write_bits(4, 16);
        bw.write_bits(0xfffb, 16);
        for &b in b"LEGO" {
            bw.write_bits(u32::from(b), 8);
        }
        // Block 3: BFINAL=1, BTYPE=01 (fixed Huffman), literal '!', EOB.
        bw.write_bits(0b011, 3);
        bw.write_bits(u32::from(bit_reverse(0x0030 + u16::from(b'!'), 8)), 8);
        bw.write_bits(0, 7);

        let stream = bw.finish();
        assert_eq!(inflate_bounded(&stream, 16)?, b"ALEGO!");
        Ok(())
    }

    #[test]
    fn inflate_into_reuses_output_buffer_without_reallocating() -> Result<(), InflateError> {
        let compressed = &[
            43, 201, 72, 85, 40, 202, 79, 206, 86, 40, 74, 204, 76, 73, 45, 42, 6, 211, 96, 145,
            98, 29, 133, 196, 188, 20, 133, 18, 168, 2, 168, 76, 82, 98, 114, 54, 0,
        ];
        let mut buf = Vec::with_capacity(64);
        inflate_into(compressed, &mut buf, 64)?;
        let ptr_after_first = buf.as_ptr();
        let cap_after_first = buf.capacity();
        inflate_into(compressed, &mut buf, 64)?;
        assert_eq!(buf.as_ptr(), ptr_after_first);
        assert_eq!(buf.capacity(), cap_after_first);
        Ok(())
    }
}
