//! Zero-dependency RFC 1952 `gzip` (RFC 1951 fixed-Huffman + LZ77 deflate) compressor.

use std::cell::RefCell;

pub(super) const MIN_COMPRESS_BYTES: usize = 512;

const WINDOW_SIZE: usize = 32_768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const HASH_SIZE: usize = 1 << 14;
const HASH_MASK: usize = HASH_SIZE - 1;
const MAX_CHAIN: usize = 24;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const NICE_MATCH: usize = 64;
const EMPTY_POS: u32 = u32::MAX;

pub(in crate::serve) fn accepts_gzip(accept_encoding: Option<&str>) -> bool {
    let Some(raw) = accept_encoding else {
        return false;
    };
    let (mut explicit_gzip, mut wildcard_allowed) = (None, false);
    for item in raw.split(',') {
        let mut parts = item.split(';');
        let coding = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        if coding.is_empty() {
            continue;
        }
        let allowed = parts.all(|param| {
            let p = param.trim();
            p.strip_prefix("q=")
                .or_else(|| p.strip_prefix("Q="))
                .is_none_or(|q| {
                    q.trim()
                        .parse::<f32>()
                        .is_ok_and(|v| v.is_finite() && v > 0.0)
                })
        });
        match coding.as_str() {
            "gzip" | "x-gzip" => explicit_gzip = Some(explicit_gzip.unwrap_or(false) || allowed),
            "*" => wildcard_allowed = wildcard_allowed || allowed,
            _ => {}
        }
    }
    explicit_gzip.unwrap_or(wildcard_allowed)
}

pub(in crate::serve) fn compress_if_smaller(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() < MIN_COMPRESS_BYTES {
        return None;
    }
    let compressed = compress(input);
    (compressed.len() < input.len()).then_some(compressed)
}

pub(super) fn compress(input: &[u8]) -> Vec<u8> {
    let mut bits = BitWriter::with_capacity((input.len() / 2).saturating_add(64));
    bits.write_header(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff]);
    bits.write_bits(0b011, 3);
    deflate_fixed(input, &mut bits);
    let (eob_code, eob_len) = FIXED_LIT[256];
    bits.write_bits(u32::from(eob_code), eob_len);
    let mut out = bits.finish();
    let isize_mod = u32::try_from(input.len() & 0xffff_ffff).unwrap_or(0);
    out.extend_from_slice(&crc32(input).to_le_bytes());
    out.extend_from_slice(&isize_mod.to_le_bytes());
    out
}

struct DeflateScratch {
    head: Vec<u32>,
    prev: Vec<u32>,
}

impl DeflateScratch {
    fn new() -> Self {
        Self {
            head: vec![EMPTY_POS; HASH_SIZE],
            prev: vec![EMPTY_POS; WINDOW_SIZE],
        }
    }

    fn reset(&mut self) {
        self.head.fill(EMPTY_POS);
        self.prev.fill(EMPTY_POS);
    }
}

thread_local! {
    static DEFLATE_SCRATCH: RefCell<DeflateScratch> = RefCell::new(DeflateScratch::new());
}

fn deflate_fixed(input: &[u8], bits: &mut BitWriter) {
    if input.is_empty() {
        return;
    }
    DEFLATE_SCRATCH.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            scratch.reset();
            let DeflateScratch { head, prev } = &mut *scratch;
            deflate_fixed_with_scratch(input, bits, head, prev);
        } else {
            let mut scratch = DeflateScratch::new();
            let DeflateScratch { head, prev } = &mut scratch;
            deflate_fixed_with_scratch(input, bits, head, prev);
        }
    });
}

fn insert_hash(input: &[u8], pos: usize, head: &mut [u32], prev: &mut [u32]) {
    if let Ok(pos_u32) = u32::try_from(pos) {
        let h = hash3(input, pos);
        prev[pos & WINDOW_MASK] = head[h];
        head[h] = pos_u32;
    }
}

fn deflate_fixed_with_scratch(
    input: &[u8],
    bits: &mut BitWriter,
    head: &mut [u32],
    prev: &mut [u32],
) {
    let (mut pos, len) = (0usize, input.len());
    while pos < len {
        let (mut best_len, mut best_dist) = (0usize, 0usize);
        if pos + MIN_MATCH <= len {
            let h = hash3(input, pos);
            let max_match = (len - pos).min(MAX_MATCH);
            let (mut cand, mut chain) = (head[h], 0usize);
            while cand != EMPTY_POS && chain < MAX_CHAIN {
                let cand_pos = usize::try_from(cand).unwrap_or(usize::MAX);
                if cand_pos >= pos || pos - cand_pos > WINDOW_SIZE {
                    break;
                }
                let can_beat = best_len == 0
                    || (best_len < max_match
                        && input[cand_pos + best_len] == input[pos + best_len]);
                if can_beat && input[cand_pos..cand_pos + 3] == input[pos..pos + 3] {
                    let mut m = 3usize;
                    while m + 8 <= max_match {
                        let a = u64::from_le_bytes(
                            input[cand_pos + m..cand_pos + m + 8]
                                .try_into()
                                .expect("8 bytes"),
                        );
                        let b = u64::from_le_bytes(
                            input[pos + m..pos + m + 8].try_into().expect("8 bytes"),
                        );
                        let diff = a ^ b;
                        if diff == 0 {
                            m += 8;
                        } else {
                            m += usize::try_from(diff.trailing_zeros() / 8).unwrap_or(0);
                            break;
                        }
                    }
                    while m < max_match && input[cand_pos + m] == input[pos + m] {
                        m += 1;
                    }
                    if m > best_len {
                        (best_len, best_dist) = (m, pos - cand_pos);
                        if best_len >= NICE_MATCH || best_len == max_match {
                            break;
                        }
                    }
                }
                cand = prev[cand_pos & WINDOW_MASK];
                chain += 1;
            }
            insert_hash(input, pos, head, prev);
        }
        if best_len >= MIN_MATCH {
            emit_match(best_len, best_dist, bits);
            let end = (pos + best_len).min(len);
            for skip in (pos + 1)..end {
                if skip + MIN_MATCH <= len {
                    insert_hash(input, skip, head, prev);
                }
            }
            pos = end;
        } else {
            let (code, code_len) = FIXED_LIT[usize::from(input[pos])];
            bits.write_bits(u32::from(code), code_len);
            pos += 1;
        }
    }
}

fn emit_match(length: usize, dist: usize, bits: &mut BitWriter) {
    let len_u16 = u16::try_from(length).expect("match length fits in u16 (<= 258)");
    let (sym, base_len, extra_bits) = LENGTH_TABLE[usize::from(LEN_LUT[length])];
    let (lit_code, lit_len) = FIXED_LIT[usize::from(sym)];
    bits.write_bits(u32::from(lit_code), lit_len);
    if extra_bits > 0 {
        bits.write_bits(u32::from(len_u16 - base_len), extra_bits);
    }
    let dist_u16 = u16::try_from(dist).expect("match distance fits in u16 (<= 32768)");
    let d_idx = usize::from(if dist <= 256 {
        DIST_LUT_SMALL[dist - 1]
    } else {
        DIST_LUT_LARGE[(dist - 1) >> 7]
    });
    let (base_dist, d_extra) = DIST_TABLE[d_idx];
    bits.write_bits(u32::from(FIXED_DIST[d_idx]), 5);
    if d_extra > 0 {
        bits.write_bits(u32::from(dist_u16 - base_dist), d_extra);
    }
}

#[inline]
fn hash3(input: &[u8], pos: usize) -> usize {
    ((usize::from(input[pos]) << 10)
        ^ (usize::from(input[pos + 1]) << 5)
        ^ usize::from(input[pos + 2]))
        & HASH_MASK
}

struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    bits: u8,
}

impl BitWriter {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            out: Vec::with_capacity(capacity),
            buf: 0,
            bits: 0,
        }
    }

    fn write_header(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.bits, 0);
        self.out.extend_from_slice(bytes);
    }

    #[inline]
    fn write_bits(&mut self, value: u32, count: u8) {
        self.buf |= u64::from(value) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.out.push(self.buf.to_le_bytes()[0]);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push(self.buf.to_le_bytes()[0]);
        }
        self.out
    }
}

const fn reverse_bits(code: u16, bits: u8) -> u16 {
    code.reverse_bits() >> (16 - bits)
}

const FIXED_LIT: [(u16, u8); 286] = build_fixed_lit();
const FIXED_DIST: [u16; 30] = build_fixed_dist();
const LENGTH_TABLE: [(u16, u16, u8); 29] = build_length_table();
const DIST_TABLE: [(u16, u8); 30] = build_dist_table();
const LEN_LUT: [u8; 259] = build_len_lut();
const DIST_LUTS: ([u8; 256], [u8; 256]) = build_dist_luts();
const DIST_LUT_SMALL: [u8; 256] = DIST_LUTS.0;
const DIST_LUT_LARGE: [u8; 256] = DIST_LUTS.1;
const CRC32_TABLE: [u32; 256] = build_crc32_table();

const fn build_fixed_lit() -> [(u16, u8); 286] {
    let mut table = [(0u16, 0u8); 286];
    let mut sym = 0u16;
    while sym < 286 {
        let (code, len) = if sym <= 143 {
            (0x0030 + sym, 8)
        } else if sym <= 255 {
            (0x0190 + (sym - 144), 9)
        } else if sym <= 279 {
            (sym - 256, 7)
        } else {
            (0x00c0 + (sym - 280), 8)
        };
        table[sym as usize] = (reverse_bits(code, len), len);
        sym += 1;
    }
    table
}

const fn build_fixed_dist() -> [u16; 30] {
    let mut table = [0u16; 30];
    let mut i = 0u16;
    while i < 30 {
        table[i as usize] = reverse_bits(i, 5);
        i += 1;
    }
    table
}

const fn build_length_table() -> [(u16, u16, u8); 29] {
    let mut table = [(0u16, 0u16, 0u8); 29];
    let (mut i, mut base) = (0u8, 3u16);
    while i < 28 {
        let extra = if i < 8 { 0 } else { (i - 4) / 4 };
        table[i as usize] = (257 + i as u16, base, extra);
        base += 1u16 << extra;
        i += 1;
    }
    table[28] = (285, 258, 0);
    table
}

const fn build_dist_table() -> [(u16, u8); 30] {
    let mut table = [(0u16, 0u8); 30];
    let (mut i, mut base) = (0u8, 1u16);
    while i < 30 {
        let extra = if i < 4 { 0 } else { (i - 2) / 2 };
        table[i as usize] = (base, extra);
        base += 1u16 << extra;
        i += 1;
    }
    table
}

const fn build_len_lut() -> [u8; 259] {
    let mut lut = [0u8; 259];
    let mut idx = 0usize;
    while idx < LENGTH_TABLE.len() {
        let (sym, base, extra) = LENGTH_TABLE[idx];
        let max = if sym == 284 {
            257
        } else {
            base as usize + ((1usize << extra) - 1)
        };
        let mut len = base as usize;
        while len <= max {
            lut[len] = idx.to_le_bytes()[0];
            len += 1;
        }
        idx += 1;
    }
    lut
}

const fn build_dist_luts() -> ([u8; 256], [u8; 256]) {
    let (mut small, mut large, mut idx) = ([0u8; 256], [0u8; 256], 0usize);
    while idx < DIST_TABLE.len() {
        let (base, extra) = DIST_TABLE[idx];
        let max = base as usize + ((1usize << extra) - 1);
        let code = idx.to_le_bytes()[0];
        if base <= 256 {
            let limit = if max > 256 { 256 } else { max };
            let mut d = base as usize;
            while d <= limit {
                small[d - 1] = code;
                d += 1;
            }
        } else {
            let (mut slot, end) = ((base as usize - 1) >> 7, (max - 1) >> 7);
            while slot <= end {
                large[slot] = code;
                slot += 1;
            }
        }
        idx += 1;
    }
    (small, large)
}

const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let (mut c, mut k) = (i, 0);
        while k < 8 {
            c = if (c & 1) != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i as usize] = c;
        i += 1;
    }
    table
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc = CRC32_TABLE[usize::from(crc.to_le_bytes()[0] ^ byte)] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::{MIN_COMPRESS_BYTES, accepts_gzip, compress, compress_if_smaller};

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut child = Command::new("gzip")
            .args(["-d", "-c"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("gzip CLI available in test environment");
        child
            .stdin
            .as_mut()
            .expect("piped stdin")
            .write_all(bytes)
            .expect("write gzip bytes");
        let output = child.wait_with_output().expect("wait gzip");
        assert!(
            output.status.success(),
            "gzip -dc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn accept_encoding_negotiation_handles_q_values_case_and_wildcards() {
        assert!(!accepts_gzip(None));
        assert!(!accepts_gzip(Some("")));
        assert!(!accepts_gzip(Some("br, deflate, zstd")));
        assert!(accepts_gzip(Some("gzip, deflate, br, zstd")));
        assert!(accepts_gzip(Some("x-gzip")));
        assert!(accepts_gzip(Some("GZIP;q=0.5, deflate")));
        assert!(!accepts_gzip(Some("gzip;q=0, deflate;q=1")));
        assert!(!accepts_gzip(Some("gzip; q=0.000, *;q=1")));
        assert!(accepts_gzip(Some("br, *;q=0.8")));
    }

    #[test]
    fn compress_produces_valid_rfc1952_streams_for_boundary_and_large_payloads() {
        assert_eq!(compress_if_smaller(b"tiny payload"), None);
        assert!(compress_if_smaller(&[0u8; MIN_COMPRESS_BYTES - 1]).is_none());

        let mut mixed_120k = Vec::with_capacity(120_000);
        for i in 0..1200 {
            let entry = format!(
                "{{\"id\":{i},\"state\":\"active\",\"mission\":\"性能调优 任务清单 #{i}\",\"free_bytes\":44206051328}}\n"
            );
            mixed_120k.extend_from_slice(entry.as_bytes());
        }

        let boundary_max_dist =
            [b"ABCD".as_slice(), &vec![b'x'; 32_764], b"ABCD".as_slice()].concat();
        let boundary_max_match = b"Z".repeat(600);
        let mut x = 0x9e37_79b9u32;
        let mut pseudorandom = Vec::with_capacity(2048);
        for _ in 0..2048 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            pseudorandom.push(x.to_le_bytes()[3]);
        }

        for case in [
            Vec::new(),
            vec![b'a'],
            "中文UTF-8混合JSON内容".repeat(40).into_bytes(),
            boundary_max_dist,
            boundary_max_match,
            pseudorandom.clone(),
            mixed_120k.clone(),
        ] {
            let gz = compress(&case);
            assert_eq!(&gz[..3], &[0x1f, 0x8b, 0x08], "RFC 1952 gzip header");
            let decoded = gunzip(&gz);
            assert_eq!(decoded, case, "roundtrip mismatch for {} B", case.len());
        }

        let shrunk = compress_if_smaller(&mixed_120k).expect("JSON shrinks well");
        assert!(
            shrunk.len() * 5 < mixed_120k.len(),
            "expected >5x compression on JSON"
        );
        assert_eq!(
            compress_if_smaller(&pseudorandom),
            None,
            "incompressible data skipped"
        );
    }

    #[test]
    fn lookup_tables_cover_all_rfc1951_lengths_and_distances() {
        for len in 3usize..=258 {
            let idx = usize::from(super::LEN_LUT[len]);
            let (sym, base, extra) = super::LENGTH_TABLE[idx];
            let max = if sym == 284 {
                257
            } else {
                usize::from(base) + ((1usize << extra) - 1)
            };
            assert!(
                (usize::from(base)..=max).contains(&len),
                "len {len} -> idx {idx} ({base}..={max})"
            );
        }
        for dist in 1usize..=32_768 {
            let idx = usize::from(if dist <= 256 {
                super::DIST_LUT_SMALL[dist - 1]
            } else {
                super::DIST_LUT_LARGE[(dist - 1) >> 7]
            });
            let (base, extra) = super::DIST_TABLE[idx];
            let max = usize::from(base) + ((1usize << extra) - 1);
            assert!(
                (usize::from(base)..=max).contains(&dist),
                "dist {dist} -> idx {idx} ({base}..={max})"
            );
        }
    }
}
