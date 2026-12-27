//! Zero-dependency Beyond-SOTA Content-Addressed Storage (CAS) & Dual-Engine Compression.
//!
//! Container (`KCAS` v3, 28-byte header):
//!   [0..4]   magic            = b"KCAS"
//!   [4..8]   version          = 3u32 LE
//!   [8..12]  flags            = codec (bits 0..3: 0=RAW, 1=KAON-LZ, 2=KAON-DEEP)
//!   [12..20] uncompressed_len = u64 LE
//!   [20..28] khash64          = 4-lane parallel 64-bit word checksum of uncompressed payload
//!   [28..]   payload
//!
//! Two complementary zero-dependency codecs selected automatically per payload:
//! 1. **KAON-LZ (Ultra-Fast Path)**:
//!    - L1-resident 12-bit stack hash table (`16 KiB`, zero heap allocs)
//!    - Skip-accelerated LZ77 (`step = 1 + (misses >> 5)`) + 8-byte `u64` XOR `tzcnt` match extension
//!    - Pre-allocated `copy_within` + doubling overlap copy + `fill` RLE decode
//!    - Parallel 256 KiB blocks (`std::thread::scope`) for payloads > 256 KiB
//! 2. **KAON-DEEP (Beyond-Zstd Multi-GB DWARF / CodeView / Binary `.obj` Path)**:
//!    - Parallel 512 KiB independent blocks (`std::thread::scope`) with full 512 KiB match window
//!    - Adaptive binary pre-filter per block:
//!      - `Filter::None`
//!      - `Filter::BcjX86` (strictly bijective x86-64 `0xE8`/`0xE9` CALL/JMP transform)
//!      - `Filter::Shuffle4` (4-byte planar AoS->SoA transpose)
//!      - `Filter::Shuffle4Delta` (4-byte planar transpose + lane-wise delta for monotonic DWARF/CodeView tables)
//!    - 4-way associative hash bucket + 3-slot repeat offsets (`rep0/rep1/rep2`) + cost-scored lazy matching
//!    - Log-coded offset split-stream (`tokens`, `literals`, `off_codes`, `extras` via rANS8 + raw packed `off_bits`)
//!    - Division-free 8-way interleaved 12-bit rANS encoder (exact `u64` reciprocal) + single-load packed `u32` LUT decoder

use crate::util::{WINDOWS, dirname, is_executable, mkdir, set_executable, sha1};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

const MAGIC: &[u8; 4] = b"KCAS";
const VERSION: u32 = 3;
const CODEC_MASK: u32 = 0x0F;
const CODEC_RAW: u32 = 0;
const CODEC_LZ: u32 = 1;
const CODEC_DEEP: u32 = 2;
const HEADER_LEN: usize = 28;

const LZ_HASH_BITS: usize = 12;
const LZ_HASH_SIZE: usize = 1 << LZ_HASH_BITS;
const LZ_MIN_MATCH: usize = 4;
const LZ_MAX_DISTANCE: usize = 65535;
const LZ_BLOCK_SIZE: usize = 256 * 1024;

const DEEP_HASH_BITS: usize = 14;
const DEEP_BUCKETS: usize = 1 << DEEP_HASH_BITS;
const DEEP_MIN_MATCH: usize = 3;
const DEEP_BLOCK_SIZE: usize = 512 * 1024;
const DEEP_MAX_DISTANCE: usize = DEEP_BLOCK_SIZE;

// 8-way 12-bit rANS constants
const RANS_BITS: u32 = 12;
const RANS_M: u32 = 1 << RANS_BITS; // 4096
const RANS_L: u32 = 1 << 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionProfile {
    /// Automatic: KAON-LZ for < 16 KiB hot artifacts, KAON-DEEP for >= 16 KiB (e.g. `.obj`/DWARF/CodeView).
    Auto,
    /// Always KAON-LZ (maximum throughput, minimum latency).
    Fast,
    /// Always KAON-DEEP (BCJ/ShuffleDelta + 4-way Repeat-Offset Split-LZ77 + 8-way rANS).
    Deep,
    /// Uncompressed raw storage.
    Off,
}

impl CompressionProfile {
    pub fn from_env() -> Self {
        match std::env::var("KAON_CAS_MODE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "fast" | "lz" | "lz4" => Self::Fast,
            "deep" | "rans" | "max" => Self::Deep,
            "off" | "none" | "raw" | "0" => Self::Off,
            _ => Self::Auto,
        }
    }
}

/// 4-lane parallel 64-bit word hash (multi-GB/s integrity checksum for KCAS v3).
#[inline]
pub fn khash64(data: &[u8]) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    let mut h0 = P1.wrapping_add(P2);
    let mut h1 = P2;
    let mut h2 = 0u64;
    let mut h3 = P1.wrapping_neg();

    let mut chunks = data.chunks_exact(32);
    for ch in &mut chunks {
        let w0 = u64::from_le_bytes(ch[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(ch[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(ch[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(ch[24..32].try_into().unwrap());

        h0 = h0.wrapping_add(w0.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        h1 = h1.wrapping_add(w1.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        h2 = h2.wrapping_add(w2.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        h3 = h3.wrapping_add(w3.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
    }

    let mut h = h0
        .rotate_left(1)
        .wrapping_add(h1.rotate_left(7))
        .wrapping_add(h2.rotate_left(12))
        .wrapping_add(h3.rotate_left(18))
        .wrapping_add(data.len() as u64);

    let mut rem = chunks.remainder();
    while rem.len() >= 8 {
        let w = u64::from_le_bytes(rem[0..8].try_into().unwrap());
        let k = w.wrapping_mul(P2).rotate_left(31).wrapping_mul(P1);
        h ^= k;
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        rem = &rem[8..];
    }
    for &b in rem {
        h ^= (b as u64).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
    }

    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^= h >> 32;
    h
}

/// Fast 64-bit hash (backed by 4-lane parallel `khash64` for multi-GB/s hashing).
#[inline]
pub fn fnv1a_64(data: &[u8]) -> u64 {
    khash64(data)
}

/// Fast 64-bit content hash of a file on disk (streaming 256 KiB chunks).
pub fn hash_file_fast(path: &str) -> Option<u64> {
    use std::io::Read;
    let mut f = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut acc: u64 = 0x9E37_79B1_85EB_CA87;
    let mut total: u64 = 0;
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        total += n as u64;
        let ch = khash64(&buf[..n]);
        acc ^= ch.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
        acc = acc.rotate_left(27).wrapping_mul(0x9E37_79B1_85EB_CA87);
    }
    Some(acc ^ total)
}

// ---------------------------------------------------------------------------
// Fast Match Helpers
// ---------------------------------------------------------------------------

#[inline(always)]
fn read_u32_ne(src: &[u8], pos: usize) -> u32 {
    u32::from_ne_bytes(src[pos..pos + 4].try_into().unwrap())
}

#[inline(always)]
fn hash4(src: &[u8], pos: usize, bits: usize) -> usize {
    let v = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap());
    ((v.wrapping_mul(2654435761)) >> (32 - bits)) as usize
}

#[inline(always)]
fn match_len_from(src: &[u8], a: usize, b: usize, start_m: usize) -> usize {
    let max_len = src.len() - b;
    let mut m = start_m;
    while m + 8 <= max_len {
        let va = u64::from_ne_bytes(src[a + m..a + m + 8].try_into().unwrap());
        let vb = u64::from_ne_bytes(src[b + m..b + m + 8].try_into().unwrap());
        let diff = va ^ vb;
        if diff != 0 {
            #[cfg(target_endian = "little")]
            {
                m += (diff.trailing_zeros() >> 3) as usize;
            }
            #[cfg(target_endian = "big")]
            {
                m += (diff.leading_zeros() >> 3) as usize;
            }
            return m;
        }
        m += 8;
    }
    while m < max_len && src[a + m] == src[b + m] {
        m += 1;
    }
    m
}

#[inline(always)]
fn write_ext_len(out: &mut Vec<u8>, mut extra: usize) {
    while extra >= 255 {
        out.push(255);
        extra -= 255;
    }
    out.push(extra as u8);
}

#[inline(always)]
fn copy_match_fast(out: &mut [u8], op: usize, dist: usize, mlen: usize) {
    if dist >= mlen {
        out.copy_within(op - dist..op - dist + mlen, op);
    } else if dist == 1 {
        let b = out[op - 1];
        out[op..op + mlen].fill(b);
    } else {
        // Overlapping copy via exponential doubling `copy_within`
        out.copy_within(op - dist..op, op);
        let mut copied = dist;
        while copied < mlen {
            let step = copied.min(mlen - copied);
            out.copy_within(op..op + step, op + copied);
            copied += step;
        }
    }
}

// ---------------------------------------------------------------------------
// Codec 1: KAON-LZ (L1-Resident Hash + Word `tzcnt` + Parallel 256 KiB Blocks)
// ---------------------------------------------------------------------------

fn compress_lz_block(src: &[u8]) -> Vec<u8> {
    if src.len() < 16 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(src.len() / 2 + 64);
    let mut table = [0u32; LZ_HASH_SIZE]; // 16 KiB stack L1-resident; stores pos + 1
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = src.len().saturating_sub(LZ_MIN_MATCH);
    let mut misses: usize = 0;

    while ip < limit {
        let h = hash4(src, ip, LZ_HASH_BITS);
        let prev1 = table[h];
        table[h] = (ip + 1) as u32;

        if prev1 == 0 {
            misses += 1;
            ip += 1 + (misses >> 5).min(32);
            continue;
        }
        let prev = (prev1 - 1) as usize;
        let dist = ip - prev;
        if dist == 0 || dist > LZ_MAX_DISTANCE || read_u32_ne(src, prev) != read_u32_ne(src, ip) {
            misses += 1;
            ip += 1 + (misses >> 5).min(32);
            continue;
        }
        misses = 0;

        let mlen = match_len_from(src, prev, ip, LZ_MIN_MATCH);
        let lit_len = ip - anchor;
        let tok_lit = lit_len.min(15);
        let tok_mat = (mlen - LZ_MIN_MATCH).min(15);
        out.push(((tok_lit as u8) << 4) | (tok_mat as u8));
        if lit_len >= 15 {
            write_ext_len(&mut out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..ip]);
        out.extend_from_slice(&(dist as u16).to_le_bytes());
        if mlen - LZ_MIN_MATCH >= 15 {
            write_ext_len(&mut out, mlen - LZ_MIN_MATCH - 15);
        }

        ip += mlen;
        anchor = ip;
        if ip < limit && ip >= 2 {
            table[hash4(src, ip - 2, LZ_HASH_BITS)] = (ip - 1) as u32;
        }
    }

    let lit_len = src.len() - anchor;
    let tok_lit = lit_len.min(15);
    out.push((tok_lit as u8) << 4);
    if lit_len >= 15 {
        write_ext_len(&mut out, lit_len - 15);
    }
    out.extend_from_slice(&src[anchor..]);
    out
}

fn decompress_lz_block(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; expected_len];
    let mut op = 0usize;
    let mut ip = 0usize;
    let slen = src.len();

    while ip < slen {
        let token = src[ip];
        ip += 1;
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= slen {
                    return Err("truncated literal length".into());
                }
                let b = src[ip] as usize;
                ip += 1;
                lit_len = lit_len.checked_add(b).ok_or_else(|| "literal length overflow".to_string())?;
                if lit_len > expected_len.saturating_sub(op) {
                    return Err("literal length exceeds output".into());
                }
                if b < 255 {
                    break;
                }
            }
        }
        if ip.checked_add(lit_len).is_none_or(|e| e > slen) || op.checked_add(lit_len).is_none_or(|e| e > expected_len) {
            return Err("truncated literal payload".into());
        }
        out[op..op + lit_len].copy_from_slice(&src[ip..ip + lit_len]);
        ip += lit_len;
        op += lit_len;
        if ip >= slen {
            break;
        }
        if ip + 2 > slen {
            return Err("truncated match offset".into());
        }
        let dist = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if dist == 0 || dist > op {
            return Err("invalid match offset".into());
        }
        let mut mlen = (token & 0x0f) as usize + LZ_MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                if ip >= slen {
                    return Err("truncated match length".into());
                }
                let b = src[ip] as usize;
                ip += 1;
                mlen = mlen.checked_add(b).ok_or_else(|| "match length overflow".to_string())?;
                if mlen > expected_len.saturating_sub(op) {
                    return Err("match length exceeds output".into());
                }
                if b < 255 {
                    break;
                }
            }
        }
        if op.checked_add(mlen).is_none_or(|e| e > expected_len) {
            return Err("decompressed output exceeds expected length".into());
        }
        copy_match_fast(&mut out, op, dist, mlen);
        op += mlen;
    }
    if op != expected_len {
        return Err(format!("decompressed length mismatch: got {op}, expected {expected_len}"));
    }
    Ok(out)
}

/// Bounded adaptive work-stealing parallel map (zero external deps, prevents thread oversubscription & DoS).
fn parallel_map_bounded<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<R>>> = (0..items.len()).map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= items.len() {
                        break;
                    }
                    let val = f(&items[idx]);
                    *slots[idx].lock().unwrap() = Some(val);
                }
            });
        }
    });
    slots.into_iter().map(|m| m.into_inner().unwrap().unwrap()).collect()
}

/// Compresses `src` using `KAON-LZ` (single-block for <= 256 KiB, bounded parallel 256 KiB blocks above).
pub fn compress_lz(src: &[u8]) -> Vec<u8> {
    if src.len() < 16 {
        return Vec::new();
    }
    if src.len() <= LZ_BLOCK_SIZE {
        let body = compress_lz_block(src);
        if body.is_empty() || body.len() + 1 >= src.len() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(1 + body.len());
        out.push(0); // single-block LZ
        out.extend_from_slice(&body);
        return out;
    }

    let chunks: Vec<&[u8]> = src.chunks(LZ_BLOCK_SIZE).collect();
    let encoded: Vec<(u8, Vec<u8>)> = parallel_map_bounded(&chunks, |&ch| {
        let c = compress_lz_block(ch);
        if !c.is_empty() && c.len() < ch.len() {
            (1u8, c)
        } else {
            (0u8, ch.to_vec())
        }
    });

    let total: usize = encoded.iter().map(|(_, b)| 9 + b.len()).sum();
    let mut out = Vec::with_capacity(5 + total);
    out.push(1); // multi-block parallel LZ
    out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    for (ch, (mode, blk)) in chunks.iter().zip(&encoded) {
        out.extend_from_slice(&(ch.len() as u32).to_le_bytes());
        out.extend_from_slice(&(blk.len() as u32).to_le_bytes());
        out.push(*mode);
        out.extend_from_slice(blk);
    }
    out
}

/// Decompresses a `KAON-LZ` stream into `expected_len` bytes.
pub fn decompress_lz(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    if src.is_empty() {
        return Err("empty KAON-LZ payload".into());
    }
    match src[0] {
        0 => decompress_lz_block(&src[1..], expected_len),
        1 => {
            if src.len() < 5 {
                return Err("truncated multi-block LZ header".into());
            }
            let num_blocks = u32::from_le_bytes(src[1..5].try_into().unwrap()) as usize;
            let max_blocks = src.len().saturating_sub(5) / 9;
            if num_blocks > max_blocks {
                return Err("corrupt multi-block LZ block count".into());
            }
            let mut pos = 5usize;
            let mut descs = Vec::with_capacity(num_blocks);
            let mut total_orig = 0usize;
            for _ in 0..num_blocks {
                if pos + 9 > src.len() {
                    return Err("truncated LZ block descriptor".into());
                }
                let orig = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap()) as usize;
                let comp = u32::from_le_bytes(src[pos + 4..pos + 8].try_into().unwrap()) as usize;
                let mode = src[pos + 8];
                pos += 9;
                if pos.checked_add(comp).is_none_or(|e| e > src.len()) {
                    return Err("truncated LZ block payload".into());
                }
                total_orig = total_orig.checked_add(orig).ok_or_else(|| "LZ total length overflow".to_string())?;
                if total_orig > expected_len {
                    return Err("multi-block LZ exceeds expected length".into());
                }
                descs.push((total_orig - orig, orig, mode, &src[pos..pos + comp]));
                pos += comp;
            }
            if total_orig != expected_len {
                return Err("multi-block LZ total length mismatch".into());
            }
            let decoded: Vec<Result<Vec<u8>, String>> = parallel_map_bounded(&descs, |&(_, orig, mode, slice)| match mode {
                0 => {
                    if slice.len() != orig {
                        Err("raw LZ block length mismatch".into())
                    } else {
                        Ok(slice.to_vec())
                    }
                }
                1 => decompress_lz_block(slice, orig),
                _ => Err("unknown LZ block mode".into()),
            });
            let mut out = Vec::with_capacity(expected_len);
            for blk in decoded {
                out.extend_from_slice(&blk?);
            }
            Ok(out)
        }
        _ => Err("unknown KAON-LZ mode".into()),
    }
}

// ---------------------------------------------------------------------------
// Reversible Binary Pre-Filters (BCJ x86-64, Shuffle4, Shuffle4+Delta)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum BlockFilter {
    None = 0,
    BcjX86 = 1,
    Shuffle4 = 2,
    Shuffle4Delta = 3,
}

/// Reversible x86-64 BCJ filter: unconditionally converts 32-bit `CALL (0xE8)` / `JMP (0xE9)`
/// relative offsets to absolute addresses (100% bijective on arbitrary byte streams).
pub fn bcj_x86_encode(data: &mut [u8]) {
    let mut i = 0;
    while i + 5 <= data.len() {
        if data[i] == 0xE8 || data[i] == 0xE9 {
            let rel = i32::from_le_bytes([data[i + 1], data[i + 2], data[i + 3], data[i + 4]]);
            let abs = rel.wrapping_add((i + 5) as i32);
            data[i + 1..i + 5].copy_from_slice(&abs.to_le_bytes());
            i += 5;
        } else {
            i += 1;
        }
    }
}

/// Exact inverse of `bcj_x86_encode` (100% bijective on arbitrary byte streams).
pub fn bcj_x86_decode(data: &mut [u8]) {
    let mut i = 0;
    while i + 5 <= data.len() {
        if data[i] == 0xE8 || data[i] == 0xE9 {
            let abs = i32::from_le_bytes([data[i + 1], data[i + 2], data[i + 3], data[i + 4]]);
            let rel = abs.wrapping_sub((i + 5) as i32);
            data[i + 1..i + 5].copy_from_slice(&rel.to_le_bytes());
            i += 5;
        } else {
            i += 1;
        }
    }
}

/// Reversible 4-byte planar shuffle (AoS -> SoA) for dense 32-bit relocation/DWARF/CodeView tables.
pub fn shuffle4_encode(src: &[u8]) -> Vec<u8> {
    let n = src.len();
    let quads = n / 4;
    let rem = n % 4;
    let mut out = vec![0u8; n];
    for q in 0..quads {
        let base = q * 4;
        out[q] = src[base];
        out[quads + q] = src[base + 1];
        out[quads * 2 + q] = src[base + 2];
        out[quads * 3 + q] = src[base + 3];
    }
    if rem > 0 {
        out[quads * 4..].copy_from_slice(&src[quads * 4..]);
    }
    out
}

/// Exact inverse of `shuffle4_encode`.
pub fn shuffle4_decode(src: &[u8]) -> Vec<u8> {
    let n = src.len();
    let quads = n / 4;
    let rem = n % 4;
    let mut out = vec![0u8; n];
    for q in 0..quads {
        let base = q * 4;
        out[base] = src[q];
        out[base + 1] = src[quads + q];
        out[base + 2] = src[quads * 2 + q];
        out[base + 3] = src[quads * 3 + q];
    }
    if rem > 0 {
        out[quads * 4..].copy_from_slice(&src[quads * 4..]);
    }
    out
}

/// Reversible 4-byte planar shuffle + per-plane delta for monotonic 32-bit DWARF/CodeView tables.
pub fn shuffle4_delta_encode(src: &[u8]) -> Vec<u8> {
    let mut out = shuffle4_encode(src);
    let quads = src.len() / 4;
    for plane in 0..4 {
        let slice = &mut out[plane * quads..(plane + 1) * quads];
        let mut prev = 0u8;
        for b in slice.iter_mut() {
            let cur = *b;
            *b = cur.wrapping_sub(prev);
            prev = cur;
        }
    }
    out
}

/// Exact inverse of `shuffle4_delta_encode`.
pub fn shuffle4_delta_decode(src: &[u8]) -> Vec<u8> {
    let mut tmp = src.to_vec();
    let quads = src.len() / 4;
    for plane in 0..4 {
        let slice = &mut tmp[plane * quads..(plane + 1) * quads];
        let mut prev = 0u8;
        for b in slice.iter_mut() {
            prev = prev.wrapping_add(*b);
            *b = prev;
        }
    }
    shuffle4_decode(&tmp)
}

/// Fast heuristic to pick the best binary pre-filter for a block without multi-pass compression.
fn detect_block_filter(block: &[u8]) -> BlockFilter {
    if block.len() < 1024 {
        return BlockFilter::None;
    }
    let sample = &block[..block.len().min(16384)];
    let mut e8_e9_hits = 0usize;
    let mut zero_lane_hits = [0usize; 4];
    for (i, &b) in sample.iter().enumerate() {
        if (b == 0xE8 || b == 0xE9) && i + 4 < sample.len() {
            let hi = sample[i + 4];
            if hi == 0x00 || hi == 0xFF {
                e8_e9_hits += 1;
            }
        }
        if b == 0 {
            zero_lane_hits[i & 3] += 1;
        }
    }
    let quads = sample.len() / 4;
    let max_z = *zero_lane_hits.iter().max().unwrap_or(&0);
    let min_z = *zero_lane_hits.iter().min().unwrap_or(&0);
    if quads > 64 && max_z > quads / 2 && (max_z - min_z) > quads / 3 {
        // Distinguish monotonic offset tables (Shuffle4Delta) from general 32-bit structs (Shuffle4)
        let mut small_delta = 0usize;
        let mut prev_w = u32::from_le_bytes(sample[0..4].try_into().unwrap());
        for q in 1..quads {
            let w = u32::from_le_bytes(sample[q * 4..q * 4 + 4].try_into().unwrap());
            let d = w.wrapping_sub(prev_w);
            if d > 0 && d <= 256 {
                small_delta += 1;
            }
            prev_w = w;
        }
        if small_delta > quads / 3 {
            return BlockFilter::Shuffle4Delta;
        }
        return BlockFilter::Shuffle4;
    }
    if e8_e9_hits >= sample.len() / 256 {
        return BlockFilter::BcjX86;
    }
    BlockFilter::None
}

// ---------------------------------------------------------------------------
// Packed Bitstream for Raw Extra Offset Bits
// ---------------------------------------------------------------------------

struct BitWriter {
    buf: Vec<u8>,
    acc: u64,
    nbits: u32,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            acc: 0,
            nbits: 0,
        }
    }

    #[inline(always)]
    fn write(&mut self, val: u32, bits: u32) {
        if bits == 0 {
            return;
        }
        self.acc |= (val as u64) << self.nbits;
        self.nbits += bits;
        while self.nbits >= 32 {
            self.buf.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.nbits -= 32;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        while self.nbits > 0 {
            self.buf.push(self.acc as u8);
            self.acc >>= 8;
            self.nbits = self.nbits.saturating_sub(8);
        }
        self.buf
    }
}

struct BitReader<'a> {
    src: &'a [u8],
    pos: usize,
    acc: u64,
    nbits: u32,
}

impl<'a> BitReader<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self {
            src,
            pos: 0,
            acc: 0,
            nbits: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        while self.nbits <= 56 && self.pos < self.src.len() {
            if self.pos + 4 <= self.src.len() && self.nbits <= 32 {
                let w = u32::from_le_bytes(self.src[self.pos..self.pos + 4].try_into().unwrap());
                self.acc |= (w as u64) << self.nbits;
                self.nbits += 32;
                self.pos += 4;
            } else {
                self.acc |= (self.src[self.pos] as u64) << self.nbits;
                self.nbits += 8;
                self.pos += 1;
            }
        }
    }

    #[inline(always)]
    fn read(&mut self, bits: u32) -> Result<u32, String> {
        if bits == 0 {
            return Ok(0);
        }
        if self.nbits < bits {
            self.refill();
            if self.nbits < bits {
                return Err("truncated offset bitstream".into());
            }
        }
        let mask = (1u64 << bits) - 1;
        let val = (self.acc & mask) as u32;
        self.acc >>= bits;
        self.nbits -= bits;
        Ok(val)
    }
}

// ---------------------------------------------------------------------------
// 8-Way Interleaved 12-bit rANS (Division-Free Encode + Single-Load u32 LUT Decode)
// ---------------------------------------------------------------------------

fn normalize_freqs(counts: &[u32; 256], total: usize) -> ([u16; 256], [u16; 256]) {
    let mut freqs = [0u16; 256];
    let mut assigned: u32 = 0;
    let mut max_sym = 0usize;
    let mut max_cnt = 0u32;

    for s in 0..256 {
        let c = counts[s];
        if c > 0 {
            if c > max_cnt {
                max_cnt = c;
                max_sym = s;
            }
            let scaled = (((c as u64) * (RANS_M as u64)) / (total as u64)).max(1) as u32;
            freqs[s] = scaled as u16;
            assigned += scaled;
        }
    }

    while assigned > RANS_M {
        let mut best = max_sym;
        let mut best_f = freqs[max_sym];
        for s in 0..256 {
            if freqs[s] > best_f {
                best_f = freqs[s];
                best = s;
            }
        }
        if freqs[best] <= 1 {
            break;
        }
        let drop = (assigned - RANS_M).min((freqs[best] - 1) as u32);
        freqs[best] -= drop as u16;
        assigned -= drop;
    }
    if assigned < RANS_M {
        freqs[max_sym] += (RANS_M - assigned) as u16;
    }

    let mut cum = [0u16; 256];
    let mut acc: u16 = 0;
    for s in 0..256 {
        cum[s] = acc;
        acc = acc.wrapping_add(freqs[s]);
    }
    (freqs, cum)
}

/// Encodes `src` using division-free 8-way interleaved 12-bit rANS. Returns `None` if incompressible.
pub fn rans8_encode(src: &[u8]) -> Option<Vec<u8>> {
    if src.len() < 64 {
        return None;
    }
    let mut counts = [0u32; 256];
    for &b in src {
        counts[b as usize] += 1;
    }
    let unique = counts.iter().filter(|&&c| c > 0).count();
    if unique <= 1 {
        let mut out = Vec::with_capacity(6);
        out.push(2); // RLE tag
        out.push(src[0]);
        out.extend_from_slice(&(src.len() as u32).to_le_bytes());
        return Some(out);
    }

    let (freqs, cum) = normalize_freqs(&counts, src.len());

    // Precompute exact reciprocal multipliers for division-free rANS encode (`x < 524288 * f < 2^31`).
    let mut rcp = [0u64; 256];
    let mut x_max_tbl = [0u32; 256];
    for s in 0..256 {
        let f = freqs[s] as u32;
        if f > 0 {
            rcp[s] = (1u64 << 32) / (f as u64);
            x_max_tbl[s] = ((RANS_L >> RANS_BITS) << 8) * f;
        }
    }

    let mut states = [RANS_L; 8];
    let mut rev_bytes: Vec<u8> = Vec::with_capacity(src.len());

    for idx in (0..src.len()).rev() {
        let lane = idx & 7;
        let sym = src[idx] as usize;
        let f = freqs[sym] as u32;
        let c = cum[sym] as u32;
        let mut x = states[lane];
        let x_max = x_max_tbl[sym];
        while x >= x_max {
            rev_bytes.push((x & 0xFF) as u8);
            x >>= 8;
        }
        // Division-free exact `(x / f, x % f)` via floor reciprocal + branchless correction
        let mut q = ((x as u64).wrapping_mul(rcp[sym]) >> 32) as u32;
        let mut r = x.wrapping_sub(q.wrapping_mul(f));
        if r >= f {
            q += 1;
            r -= f;
        }
        states[lane] = (q << RANS_BITS) + r + c;
    }

    let header_est = 1 + 2 + unique * 3 + 32;
    if header_est + rev_bytes.len() >= src.len() {
        return None;
    }

    let mut out = Vec::with_capacity(header_est + rev_bytes.len());
    out.push(1); // tag = 1 (8-way rANS)
    out.extend_from_slice(&(unique as u16).to_le_bytes());
    for s in 0..256 {
        if freqs[s] > 0 {
            out.push(s as u8);
            out.extend_from_slice(&freqs[s].to_le_bytes());
        }
    }
    for &st in &states {
        out.extend_from_slice(&st.to_le_bytes());
    }
    rev_bytes.reverse();
    out.extend_from_slice(&rev_bytes);
    Some(out)
}

/// Decodes an 8-way interleaved 12-bit rANS stream using a single-load packed `u32` LUT (16 KiB L1-resident).
pub fn rans8_decode(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    if src.is_empty() {
        return Err("empty rANS stream".into());
    }
    match src[0] {
        2 => {
            if src.len() < 6 {
                return Err("truncated RLE rANS stream".into());
            }
            let b = src[1];
            let len = u32::from_le_bytes([src[2], src[3], src[4], src[5]]) as usize;
            if len != expected_len {
                return Err("rANS RLE length mismatch".into());
            }
            Ok(vec![b; expected_len])
        }
        1 => {
            if src.len() < 3 {
                return Err("truncated rANS header".into());
            }
            let unique = u16::from_le_bytes([src[1], src[2]]) as usize;
            if unique > 256 {
                return Err("invalid rANS symbol count".into());
            }
            let mut pos = 3;
            if pos + unique * 3 + 32 > src.len() {
                return Err("truncated rANS frequency table".into());
            }
            let mut freqs = [0u16; 256];
            for _ in 0..unique {
                let s = src[pos] as usize;
                let f = u16::from_le_bytes([src[pos + 1], src[pos + 2]]);
                freqs[s] = f;
                pos += 3;
            }
            // Single-load packed LUT: bits 0..8 = sym, bits 8..20 = freq, bits 20..32 = slot - cum[sym]
            let mut lut = [0u32; RANS_M as usize];
            let mut acc = 0usize;
            for s in 0..256 {
                let f = freqs[s] as usize;
                if f == 0 {
                    continue;
                }
                if acc + f > RANS_M as usize {
                    return Err("corrupt rANS frequency sum".into());
                }
                let base_entry = (s as u32) | ((f as u32) << 8);
                for rem in 0..f {
                    lut[acc + rem] = base_entry | ((rem as u32) << 20);
                }
                acc += f;
            }
            if acc != RANS_M as usize {
                return Err("corrupt rANS frequency total".into());
            }

            let mut states = [0u32; 8];
            for lane in 0..8 {
                states[lane] = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap());
                pos += 4;
            }

            let mask = RANS_M - 1;
            let mut out = vec![0u8; expected_len];
            let mut ip = pos;
            let slen = src.len();

            let full_groups = expected_len / 8;
            for g in 0..full_groups {
                let base = g * 8;
                let dst = &mut out[base..base + 8];
                if ip + 16 <= slen {
                    // Fast path: 8 lanes with <= 2 refill bytes each, zero inner bounds checks
                    for lane in 0..8 {
                        let x = states[lane];
                        let e = lut[(x & mask) as usize];
                        dst[lane] = e as u8;
                        let f = (e >> 8) & 0xFFF;
                        let rem = e >> 20;
                        let mut nx = f.wrapping_mul(x >> RANS_BITS).wrapping_add(rem);
                        if nx < RANS_L {
                            nx = (nx << 8) | (src[ip] as u32);
                            ip += 1;
                            if nx < RANS_L {
                                nx = (nx << 8) | (src[ip] as u32);
                                ip += 1;
                            }
                        }
                        states[lane] = nx;
                    }
                } else {
                    for lane in 0..8 {
                        let x = states[lane];
                        let e = lut[(x & mask) as usize];
                        dst[lane] = e as u8;
                        let f = (e >> 8) & 0xFFF;
                        let rem = e >> 20;
                        let mut nx = f.wrapping_mul(x >> RANS_BITS).wrapping_add(rem);
                        while nx < RANS_L && ip < slen {
                            nx = (nx << 8) | (src[ip] as u32);
                            ip += 1;
                        }
                        states[lane] = nx;
                    }
                }
            }
            for idx in (full_groups * 8)..expected_len {
                let lane = idx & 7;
                let x = states[lane];
                let e = lut[(x & mask) as usize];
                out[idx] = e as u8;
                let f = (e >> 8) & 0xFFF;
                let rem = e >> 20;
                let mut nx = f.wrapping_mul(x >> RANS_BITS).wrapping_add(rem);
                while nx < RANS_L && ip < slen {
                    nx = (nx << 8) | (src[ip] as u32);
                    ip += 1;
                }
                states[lane] = nx;
            }
            Ok(out)
        }
        _ => Err("unknown rANS stream tag".into()),
    }
}

// ---------------------------------------------------------------------------
// Codec 2: KAON-DEEP (Adaptive Filter + 4-Way Repeat-Offset Split-LZ77 + rANS8)
// ---------------------------------------------------------------------------

fn write_substream(dst: &mut Vec<u8>, raw: &[u8]) {
    dst.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    if let Some(enc) = rans8_encode(raw) {
        if enc.len() < raw.len() {
            dst.push(1); // rANS encoded
            dst.extend_from_slice(&(enc.len() as u32).to_le_bytes());
            dst.extend_from_slice(&enc);
            return;
        }
    }
    dst.push(0); // raw
    dst.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    dst.extend_from_slice(raw);
}

fn read_substream(src: &[u8], pos: &mut usize, max_orig_len: usize) -> Result<Vec<u8>, String> {
    if *pos + 9 > src.len() {
        return Err("truncated substream header".into());
    }
    let orig_len = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap()) as usize;
    let mode = src[*pos + 4];
    let comp_len = u32::from_le_bytes(src[*pos + 5..*pos + 9].try_into().unwrap()) as usize;
    *pos += 9;
    if orig_len > max_orig_len {
        return Err("substream length exceeds block limit".into());
    }
    if pos.checked_add(comp_len).is_none_or(|e| e > src.len()) {
        return Err("truncated substream payload".into());
    }
    let slice = &src[*pos..*pos + comp_len];
    *pos += comp_len;
    match mode {
        0 => {
            if slice.len() != orig_len {
                return Err("raw substream length mismatch".into());
            }
            Ok(slice.to_vec())
        }
        1 => rans8_decode(slice, orig_len),
        _ => Err("invalid substream mode".into()),
    }
}

#[inline(always)]
fn offset_cost_bits(dist: usize, rep: &[usize; 3]) -> i32 {
    if dist == rep[0] {
        0
    } else if dist == rep[1] || dist == rep[2] {
        1
    } else {
        3 + (31 - (dist as u32).leading_zeros()) as i32
    }
}

#[inline(always)]
fn find_best_match(
    work: &[u8],
    ip: usize,
    buckets: &[[u32; 4]],
    rep: &[usize; 3],
) -> (usize, usize, i32) {
    let mut best_dist = 0usize;
    let mut best_len = 0usize;
    let mut best_score = 0i32;

    // 1. Check 3 repeat offsets first (min match 3, near-zero offset bit cost!)
    for (ri, &rdist) in rep.iter().enumerate() {
        if rdist > 0 && rdist <= ip {
            let prev = ip - rdist;
            if work[prev] == work[ip]
                && work[prev + 1] == work[ip + 1]
                && work[prev + 2] == work[ip + 2]
            {
                let mlen = match_len_from(work, prev, ip, 3);
                let cost = if ri == 0 { 0 } else { 1 };
                let score = (mlen as i32) * 8 - cost;
                if score > best_score {
                    best_score = score;
                    best_len = mlen;
                    best_dist = rdist;
                }
            }
        }
    }

    // 2. Check 4-way associative hash bucket for 4-byte matches across full 512 KiB window
    if ip + 4 <= work.len() && best_len < 128 {
        let h = hash4(work, ip, DEEP_HASH_BITS);
        let cur4 = read_u32_ne(work, ip);
        let slot = &buckets[h];
        for &prev1 in slot {
            if prev1 == 0 {
                break;
            }
            let prev = (prev1 - 1) as usize;
            let dist = ip - prev;
            if dist == 0 || dist > DEEP_MAX_DISTANCE {
                continue;
            }
            if read_u32_ne(work, prev) == cur4 {
                let mlen = match_len_from(work, prev, ip, 4);
                let score = (mlen as i32) * 8 - offset_cost_bits(dist, rep);
                if score > best_score {
                    best_score = score;
                    best_len = mlen;
                    best_dist = dist;
                }
            }
        }
    }

    (best_dist, best_len, best_score)
}

#[inline(always)]
fn insert_hash(buckets: &mut [[u32; 4]], work: &[u8], pos: usize) {
    let h = hash4(work, pos, DEEP_HASH_BITS);
    let slot = &mut buckets[h];
    slot[3] = slot[2];
    slot[2] = slot[1];
    slot[1] = slot[0];
    slot[0] = (pos + 1) as u32;
}

/// Compresses a single block (<= 512 KiB) with adaptive filter + 4-way repeat-offset split-LZ77 + rANS8.
fn compress_deep_block(block: &[u8]) -> Vec<u8> {
    let filter = detect_block_filter(block);
    let transformed_owned;
    let work: &[u8] = match filter {
        BlockFilter::None => block,
        BlockFilter::BcjX86 => {
            let mut v = block.to_vec();
            bcj_x86_encode(&mut v);
            transformed_owned = v;
            &transformed_owned
        }
        BlockFilter::Shuffle4 => {
            transformed_owned = shuffle4_encode(block);
            &transformed_owned
        }
        BlockFilter::Shuffle4Delta => {
            transformed_owned = shuffle4_delta_encode(block);
            &transformed_owned
        }
    };

    let mut tokens: Vec<u8> = Vec::with_capacity(work.len() / 8);
    let mut literals: Vec<u8> = Vec::with_capacity(work.len() / 2);
    let mut off_codes: Vec<u8> = Vec::with_capacity(work.len() / 8);
    let mut extras: Vec<u8> = Vec::with_capacity(work.len() / 32);
    let mut off_bits = BitWriter::with_capacity(work.len() / 6);

    let mut buckets = vec![[0u32; 4]; DEEP_BUCKETS]; // 256 KiB (fits in L2 cache)
    let mut rep = [1usize, 4usize, 8usize];
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = work.len().saturating_sub(4);

    while ip < limit {
        let (mut best_dist, mut best_len, best_score) = find_best_match(work, ip, &buckets, &rep);
        insert_hash(&mut buckets, work, ip);

        if best_len < DEEP_MIN_MATCH {
            ip += 1;
            continue;
        }

        // Cost-scored lazy matching at `ip + 1`
        if ip + 1 < limit && best_len < 64 {
            let (d2, l2, s2) = find_best_match(work, ip + 1, &buckets, &rep);
            if l2 >= DEEP_MIN_MATCH && s2 > best_score + 6 {
                insert_hash(&mut buckets, work, ip + 1);
                ip += 1;
                best_dist = d2;
                best_len = l2;
            }
        }

        let lit_len = ip - anchor;
        let tok_lit = lit_len.min(15);
        let tok_mat = (best_len - DEEP_MIN_MATCH).min(15);
        tokens.push(((tok_lit as u8) << 4) | (tok_mat as u8));
        if lit_len >= 15 {
            write_ext_len(&mut extras, lit_len - 15);
        }
        literals.extend_from_slice(&work[anchor..ip]);

        // Encode repeat-offset or log-coded distance
        if best_dist == rep[0] {
            off_codes.push(0);
        } else if best_dist == rep[1] {
            off_codes.push(1);
            rep.swap(0, 1);
        } else if best_dist == rep[2] {
            off_codes.push(2);
            rep = [rep[2], rep[0], rep[1]];
        } else {
            let nbits = 31 - (best_dist as u32).leading_zeros();
            off_codes.push((3 + nbits) as u8);
            if nbits > 0 {
                let extra = (best_dist as u32) & ((1u32 << nbits) - 1);
                off_bits.write(extra, nbits);
            }
            rep = [best_dist, rep[0], rep[1]];
        }

        if best_len - DEEP_MIN_MATCH >= 15 {
            write_ext_len(&mut extras, best_len - DEEP_MIN_MATCH - 15);
        }

        let next_ip = ip + best_len;
        // Sparse hash updates inside matched region for better future match density
        if next_ip < limit {
            if ip + 1 < next_ip {
                insert_hash(&mut buckets, work, ip + 1);
            }
            if next_ip >= 2 && next_ip - 2 > ip + 1 {
                insert_hash(&mut buckets, work, next_ip - 2);
            }
        }
        ip = next_ip;
        anchor = ip;
    }

    // Trailing literals
    let lit_len = work.len() - anchor;
    let tok_lit = lit_len.min(15);
    tokens.push((tok_lit as u8) << 4);
    if lit_len >= 15 {
        write_ext_len(&mut extras, lit_len - 15);
    }
    literals.extend_from_slice(&work[anchor..]);

    let raw_bits = off_bits.finish();

    let mut deep_out = Vec::with_capacity(block.len() / 2 + 64);
    deep_out.push(2); // block mode = SPLIT-LZ77 + RepeatOff + rANS8
    deep_out.push(filter as u8);
    write_substream(&mut deep_out, &tokens);
    write_substream(&mut deep_out, &literals);
    write_substream(&mut deep_out, &off_codes);
    write_substream(&mut deep_out, &extras);
    deep_out.extend_from_slice(&(raw_bits.len() as u32).to_le_bytes());
    deep_out.extend_from_slice(&raw_bits);

    if deep_out.len() < block.len() {
        return deep_out;
    }

    let mut raw_out = Vec::with_capacity(2 + block.len());
    raw_out.push(0);
    raw_out.push(0);
    raw_out.extend_from_slice(block);
    raw_out
}

fn decompress_deep_block(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if src.len() < 2 {
        return Err("truncated deep block header".into());
    }
    let mode = src[0];
    let filter = src[1];
    let body = &src[2..];
    match mode {
        0 => {
            if body.len() != expected_len {
                return Err("raw block length mismatch".into());
            }
            Ok(body.to_vec())
        }
        2 => {
            let max_sub = expected_len.saturating_add(64);
            let mut pos = 0;
            let tokens = read_substream(body, &mut pos, max_sub)?;
            let literals = read_substream(body, &mut pos, max_sub)?;
            let off_codes = read_substream(body, &mut pos, max_sub)?;
            let extras = read_substream(body, &mut pos, max_sub)?;
            if pos + 4 > body.len() {
                return Err("truncated off_bits length".into());
            }
            let bits_len = u32::from_le_bytes(body[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if pos.checked_add(bits_len).is_none_or(|e| e > body.len()) {
                return Err("truncated off_bits payload".into());
            }
            let mut bit_reader = BitReader::new(&body[pos..pos + bits_len]);

            let mut out = vec![0u8; expected_len];
            let mut op = 0usize;
            let mut lit_i = 0usize;
            let mut off_i = 0usize;
            let mut ext_i = 0usize;
            let mut rep = [1usize, 4usize, 8usize];

            let read_ext = |ext: &[u8], idx: &mut usize, cap: usize| -> Result<usize, String> {
                let mut total = 0usize;
                loop {
                    if *idx >= ext.len() {
                        return Err("truncated extra length".into());
                    }
                    let b = ext[*idx] as usize;
                    *idx += 1;
                    total = total.checked_add(b).ok_or_else(|| "extra length overflow".to_string())?;
                    if total > cap {
                        return Err("extra length exceeds block limit".into());
                    }
                    if b < 255 {
                        return Ok(total);
                    }
                }
            };

            let num_tokens = tokens.len();
            for (ti, &tok) in tokens.iter().enumerate() {
                let mut lit_len = (tok >> 4) as usize;
                if lit_len == 15 {
                    lit_len += read_ext(&extras, &mut ext_i, expected_len.saturating_sub(op))?;
                }
                if lit_i.checked_add(lit_len).is_none_or(|e| e > literals.len())
                    || op.checked_add(lit_len).is_none_or(|e| e > expected_len)
                {
                    return Err("truncated split literals".into());
                }
                out[op..op + lit_len].copy_from_slice(&literals[lit_i..lit_i + lit_len]);
                lit_i += lit_len;
                op += lit_len;

                if ti + 1 == num_tokens && off_i >= off_codes.len() {
                    break;
                }
                if off_i >= off_codes.len() {
                    return Err("truncated split off_codes".into());
                }
                let code = off_codes[off_i];
                off_i += 1;
                let dist = match code {
                    0 => rep[0],
                    1 => {
                        rep.swap(0, 1);
                        rep[0]
                    }
                    2 => {
                        rep = [rep[2], rep[0], rep[1]];
                        rep[0]
                    }
                    c if c <= 22 => {
                        let nbits = (c - 3) as u32;
                        let extra = bit_reader.read(nbits)? as usize;
                        let d = (1usize << nbits) | extra;
                        rep = [d, rep[0], rep[1]];
                        d
                    }
                    _ => return Err("invalid offset code".into()),
                };
                if dist == 0 || dist > op {
                    return Err("invalid split match offset".into());
                }
                let mut mlen = (tok & 0x0f) as usize + DEEP_MIN_MATCH;
                if (tok & 0x0f) == 15 {
                    mlen += read_ext(&extras, &mut ext_i, expected_len.saturating_sub(op))?;
                }
                if op.checked_add(mlen).is_none_or(|e| e > expected_len) {
                    return Err("split output exceeds expected length".into());
                }
                copy_match_fast(&mut out, op, dist, mlen);
                op += mlen;
            }
            if op != expected_len {
                return Err(format!("deep block length mismatch: got {op}, expected {expected_len}"));
            }
            match filter {
                0 => Ok(out),
                1 => {
                    bcj_x86_decode(&mut out);
                    Ok(out)
                }
                2 => Ok(shuffle4_decode(&out)),
                3 => Ok(shuffle4_delta_decode(&out)),
                _ => Err("unknown block filter".into()),
            }
        }
        _ => Err("unknown deep block mode".into()),
    }
}

/// Parallel multi-block `KAON-DEEP` compressor (512 KiB independent blocks).
pub fn compress_deep(src: &[u8]) -> Vec<u8> {
    if src.is_empty() {
        return Vec::new();
    }
    let chunks: Vec<&[u8]> = src.chunks(DEEP_BLOCK_SIZE).collect();
    let encoded_blocks: Vec<Vec<u8>> = parallel_map_bounded(&chunks, |&ch| compress_deep_block(ch));

    let total_payload: usize = encoded_blocks.iter().map(|b| 8 + b.len()).sum();
    let mut out = Vec::with_capacity(4 + total_payload);
    out.extend_from_slice(&(encoded_blocks.len() as u32).to_le_bytes());
    for (ch, blk) in chunks.iter().zip(&encoded_blocks) {
        out.extend_from_slice(&(ch.len() as u32).to_le_bytes());
        out.extend_from_slice(&(blk.len() as u32).to_le_bytes());
        out.extend_from_slice(blk);
    }
    out
}

/// Parallel multi-block `KAON-DEEP` decompressor.
pub fn decompress_deep(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    if src.len() < 4 {
        return Err("truncated deep container".into());
    }
    let num_blocks = u32::from_le_bytes(src[0..4].try_into().unwrap()) as usize;
    let max_blocks = src.len().saturating_sub(4) / 8;
    if num_blocks > max_blocks {
        return Err("corrupt deep container block count".into());
    }
    let mut pos = 4usize;
    let mut descriptors = Vec::with_capacity(num_blocks);
    let mut total_orig = 0usize;
    for _ in 0..num_blocks {
        if pos + 8 > src.len() {
            return Err("truncated deep block descriptor".into());
        }
        let orig = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap()) as usize;
        let comp = u32::from_le_bytes(src[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos.checked_add(comp).is_none_or(|e| e > src.len()) {
            return Err("truncated deep block slice".into());
        }
        total_orig = total_orig.checked_add(orig).ok_or_else(|| "deep total length overflow".to_string())?;
        if total_orig > expected_len {
            return Err("deep container exceeds expected length".into());
        }
        descriptors.push((orig, &src[pos..pos + comp]));
        pos += comp;
    }
    if total_orig != expected_len {
        return Err("deep container total length mismatch".into());
    }

    let decoded_blocks: Vec<Result<Vec<u8>, String>> = parallel_map_bounded(&descriptors, |&(orig, slice)| decompress_deep_block(slice, orig));

    let mut out = Vec::with_capacity(expected_len);
    for res in decoded_blocks {
        out.extend_from_slice(&res?);
    }
    if out.len() != expected_len {
        return Err(format!("deep output length mismatch: got {}, expected {expected_len}", out.len()));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// KCAS v3 Container Encoding / Decoding
// ---------------------------------------------------------------------------

/// Encodes a payload into a checksummed `KCAS` v3 container using the selected `CompressionProfile`.
pub fn encode_kcas_profile(raw: &[u8], profile: CompressionProfile) -> Vec<u8> {
    let checksum = khash64(raw);
    let (codec, body) = if raw.len() < 64 || profile == CompressionProfile::Off {
        (CODEC_RAW, Vec::new())
    } else {
        let use_deep = match profile {
            CompressionProfile::Deep => true,
            CompressionProfile::Fast => false,
            CompressionProfile::Auto => raw.len() >= 16 * 1024,
            CompressionProfile::Off => false,
        };
        if use_deep {
            let c = compress_deep(raw);
            if !c.is_empty() && c.len() < raw.len() {
                (CODEC_DEEP, c)
            } else {
                (CODEC_RAW, Vec::new())
            }
        } else {
            let c = compress_lz(raw);
            if !c.is_empty() && c.len() < raw.len() {
                (CODEC_LZ, c)
            } else {
                (CODEC_RAW, Vec::new())
            }
        }
    };

    let payload = if codec != CODEC_RAW { body.as_slice() } else { raw };
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&codec.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Encodes a payload into a checksummed `KCAS` v3 container (`Auto` when `compress == true`, else `Off`).
pub fn encode_kcas(raw: &[u8], compress: bool) -> Vec<u8> {
    let profile = if compress {
        CompressionProfile::from_env()
    } else {
        CompressionProfile::Off
    };
    encode_kcas_profile(raw, profile)
}

/// Decodes and verifies a `KCAS` v3 container.
pub fn decode_kcas(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < HEADER_LEN || &data[0..4] != MAGIC {
        return Err("invalid KCAS header".into());
    }
    let ver = u32::from_le_bytes(data[4..8].try_into().unwrap());
    if ver != VERSION {
        return Err(format!("unsupported KCAS version {ver}"));
    }
    let flags = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if flags & !CODEC_MASK != 0 {
        return Err(format!("unsupported KCAS flags {flags:#x}"));
    }
    let orig_len_u64 = u64::from_le_bytes(data[12..20].try_into().unwrap());
    let orig_len = usize::try_from(orig_len_u64).map_err(|_| "KCAS length overflow".to_string())?;
    let expected_hash = u64::from_le_bytes(data[20..28].try_into().unwrap());
    let body = &data[HEADER_LEN..];

    let codec = flags & CODEC_MASK;
    if codec == CODEC_RAW && orig_len != body.len() {
        return Err(format!("KCAS raw length mismatch: {} vs {orig_len}", body.len()));
    }
    if codec != CODEC_RAW && orig_len > body.len().saturating_mul(2048).max(256 * 1024) {
        return Err("KCAS decompressed length exceeds safety bound".into());
    }

    let raw = match codec {
        CODEC_RAW => body.to_vec(),
        CODEC_LZ => decompress_lz(body, orig_len)?,
        CODEC_DEEP => decompress_deep(body, orig_len)?,
        other => return Err(format!("unsupported KCAS codec {other}")),
    };
    if raw.len() != orig_len {
        return Err(format!("KCAS length mismatch: {} vs {orig_len}", raw.len()));
    }
    if khash64(&raw) != expected_hash {
        return Err("KCAS checksum mismatch (corrupt cache entry)".into());
    }
    Ok(raw)
}

// ---------------------------------------------------------------------------
// Content-Addressed Artifact Store
// ---------------------------------------------------------------------------

/// In the length of a file's name: the file is a program, or a shared library that is marked like one.
const EXECUTABLE: u32 = 1 << 31;

/// Where a file of a bundle is.
fn place(build_dir: &str, rel: &str) -> String {
    if Path::new(rel).is_absolute() { rel.to_string() } else { format!("{build_dir}/{rel}") }
}

pub struct CasStore {
    pub dir: String,
    pub compress: bool,
}

impl CasStore {
    pub fn new(dir: String, compress: bool) -> Self {
        Self { dir, compress }
    }

    pub fn default_dir() -> String {
        if crate::util::WINDOWS {
            std::env::var("LOCALAPPDATA")
                .map(|b| format!("{}/kaon/cas", crate::util::slashes(&b)))
                .unwrap_or_else(|_| "kaon-cas".into())
        } else {
            std::env::var("XDG_CACHE_HOME")
                .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.cache")))
                .map(|b| format!("{b}/kaon/cas"))
                .unwrap_or_else(|_| "/tmp/kaon-cas".into())
        }
    }

    pub fn action_key(cmd_hash: u64, inputs: &[(String, u64)], outputs: &[String]) -> String {
        let mut s = format!("kaon-cas-v4:{cmd_hash:016x}\n");
        for (p, h) in inputs {
            s.push_str(p);
            s.push(':');
            s.push_str(&format!("{h:016x}\n"));
        }
        s.push_str("--outs--\n");
        for o in outputs {
            s.push_str(o);
            s.push('\n');
        }
        sha1(&s)
    }

    fn blob_path(&self, key: &str) -> String {
        format!("{}/{}/{key}.kcas", self.dir, &key[..2])
    }

    /// `files` have what was read from those in `build_dir`.
    pub fn put_bundle(&self, key: &str, build_dir: &str, files: &[(String, Vec<u8>)]) -> Result<(), String> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&(files.len() as u32).to_le_bytes());
        for (rel, bytes) in files {
            let rb = rel.as_bytes();
            let flag = if !WINDOWS && is_executable(&place(build_dir, rel)) { EXECUTABLE } else { 0 };
            raw.extend_from_slice(&(rb.len() as u32 | flag).to_le_bytes());
            raw.extend_from_slice(rb);
            raw.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            raw.extend_from_slice(bytes);
        }
        let encoded = encode_kcas(&raw, self.compress);
        let dst = self.blob_path(key);
        let parent = dirname(&dst);
        if !parent.is_empty() {
            let _ = mkdir(parent);
        }
        let tmp = format!("{dst}.tmp.{}", std::process::id());
        fs::write(&tmp, &encoded).map_err(|e| format!("CAS write {tmp}: {e}"))?;
        let _ = fs::rename(&tmp, &dst);
        let _ = fs::remove_file(&tmp);
        Ok(())
    }

    pub fn restore_bundle(&self, key: &str, build_dir: &str) -> Option<HashMap<String, usize>> {
        let path = self.blob_path(key);
        let data = fs::read(&path).ok()?;
        let raw = decode_kcas(&data).ok()?;
        if raw.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(raw[0..4].try_into().ok()?) as usize;
        let mut pos = 4usize;
        let mut restored = HashMap::with_capacity(count);
        for _ in 0..count {
            if pos + 4 > raw.len() {
                return None;
            }
            let head = u32::from_le_bytes(raw[pos..pos + 4].try_into().ok()?);
            let (rlen, executable) = ((head & !EXECUTABLE) as usize, head & EXECUTABLE != 0);
            pos += 4;
            if pos + rlen + 8 > raw.len() {
                return None;
            }
            let rel = std::str::from_utf8(&raw[pos..pos + rlen]).ok()?;
            pos += rlen;
            let blen = u64::from_le_bytes(raw[pos..pos + 8].try_into().ok()?) as usize;
            pos += 8;
            if pos + blen > raw.len() {
                return None;
            }
            let bytes = &raw[pos..pos + blen];
            pos += blen;

            let full = place(build_dir, rel);
            let parent = dirname(&full);
            if !parent.is_empty() {
                let _ = mkdir(parent);
            }
            fs::write(&full, bytes).ok()?;
            set_executable(&full, executable).ok()?;
            restored.insert(rel.to_string(), blen);
        }
        Some(restored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kcas_roundtrip_compressible_and_incompressible() {
        let mut text = Vec::new();
        for i in 0..200 {
            text.extend_from_slice(format!("kaon-shuriken-cas-entry-{i:04}-payload-repeated-data\n").as_bytes());
        }
        let enc = encode_kcas_profile(&text, CompressionProfile::Fast);
        assert!(enc.len() < text.len() / 2, "expected strong LZ compression, got {} vs {}", enc.len(), text.len());
        let dec = decode_kcas(&enc).unwrap();
        assert_eq!(dec, text);

        // Incompressible pseudo-random bytes
        let mut rand_bytes = Vec::with_capacity(2048);
        let mut x: u64 = 0x123456789abcdef0;
        for _ in 0..2048 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            rand_bytes.push(x as u8);
        }
        let enc_r = encode_kcas_profile(&rand_bytes, CompressionProfile::Auto);
        assert_eq!(decode_kcas(&enc_r).unwrap(), rand_bytes);
    }

    #[test]
    fn deep_codec_beats_lz_on_dwarf_and_x86_obj_patterns() {
        let mut data = Vec::with_capacity(64 * 1024);
        // 32 KiB monotonic 32-bit DWARF/relocation table
        for i in 0u32..8192 {
            data.extend_from_slice(&(i * 4).to_le_bytes());
        }
        // 32 KiB x86-64 code with repeated CALL 0xE8 to same target address
        for i in 0..6400usize {
            let target = 0x10000i32;
            let pc = (data.len() + 5) as i32;
            let rel = target.wrapping_sub(pc);
            data.push(0xE8);
            data.extend_from_slice(&rel.to_le_bytes());
            if i % 3 == 0 {
                data.push(0x90);
            }
        }
        let enc_lz = encode_kcas_profile(&data, CompressionProfile::Fast);
        let enc_deep = encode_kcas_profile(&data, CompressionProfile::Deep);
        assert_eq!(decode_kcas(&enc_lz).unwrap(), data);
        assert_eq!(decode_kcas(&enc_deep).unwrap(), data);
        assert!(
            enc_deep.len() < enc_lz.len(),
            "expected KAON-DEEP ({}) to beat KAON-LZ ({}) on DWARF+x86 obj payload",
            enc_deep.len(),
            enc_lz.len()
        );
    }

    #[test]
    fn rans8_and_binary_filters_roundtrip_exact() {
        let sample = b"The quick brown fox jumps over the lazy dog. ".repeat(17);
        let enc = rans8_encode(&sample).unwrap();
        assert!(enc.len() < sample.len());
        assert_eq!(rans8_decode(&enc, sample.len()).unwrap(), sample);

        let mut code = vec![0x55, 0x48, 0x89, 0xE5, 0xE8, 0x10, 0x00, 0x00, 0x00, 0xE9, 0xF0, 0xFF, 0xFF, 0xFF, 0xC3];
        let orig = code.clone();
        bcj_x86_encode(&mut code);
        assert_ne!(code, orig);
        bcj_x86_decode(&mut code);
        assert_eq!(code, orig);

        let s_orig: Vec<u8> = (0u8..103).collect();
        let sh = shuffle4_encode(&s_orig);
        assert_eq!(shuffle4_decode(&sh), s_orig);

        let shd = shuffle4_delta_encode(&s_orig);
        assert_eq!(shuffle4_delta_decode(&shd), s_orig);
    }

    #[test]
    fn cas_store_put_and_restore() {
        let dir = format!("{}/kaon_cas_test_{}", std::env::temp_dir().display(), std::process::id());
        let build = format!("{dir}/build");
        let _ = fs::remove_dir_all(&dir);
        let store = CasStore::new(format!("{dir}/store"), true);
        let key = CasStore::action_key(42, &[("a.c".into(), 99)], &["a.o".into()]);
        let files = [("a.o".to_string(), b"object-bytes-1234567890".repeat(20)), ("app".to_string(), b"program".to_vec())];
        mkdir(&build).unwrap();
        for (name, bytes) in &files {
            fs::write(format!("{build}/{name}"), bytes).unwrap();
        }
        set_executable(&format!("{build}/app"), true).unwrap();
        store.put_bundle(&key, &build, &files).unwrap();
        fs::remove_dir_all(&build).unwrap();
        let restored = store.restore_bundle(&key, &build).unwrap();
        assert_eq!(restored.get("a.o"), Some(&460));
        for (name, bytes) in &files {
            assert_eq!(fs::read(format!("{build}/{name}")).unwrap(), *bytes);
        }
        assert!(is_executable(&format!("{build}/app")));
        assert!(WINDOWS || !is_executable(&format!("{build}/a.o")));
        let _ = fs::remove_dir_all(&dir);
    }
}
