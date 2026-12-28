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
    // Fast inline 8-byte SWAR check for short matches; escalate to AVX-512/AVX2 SIMD for long matches.
    if m + 8 <= max_len {
        let va = u64::from_ne_bytes(src[a + m..a + m + 8].try_into().unwrap());
        let vb = u64::from_ne_bytes(src[b + m..b + m + 8].try_into().unwrap());
        let diff = va ^ vb;
        if diff != 0 {
            #[cfg(target_endian = "little")]
            {
                return m + (diff.trailing_zeros() >> 3) as usize;
            }
            #[cfg(target_endian = "big")]
            {
                return m + (diff.leading_zeros() >> 3) as usize;
            }
        }
        m += 8;
    }
    if max_len - m >= 32 {
        return m + crate::simd::match_len_simd(&src[a + m..a + max_len], &src[b + m..b + max_len]);
    }
    while m + 8 <= max_len {
        let va = u64::from_ne_bytes(src[a + m..a + m + 8].try_into().unwrap());
        let vb = u64::from_ne_bytes(src[b + m..b + m + 8].try_into().unwrap());
        let diff = va ^ vb;
        if diff != 0 {
            #[cfg(target_endian = "little")]
            {
                return m + (diff.trailing_zeros() >> 3) as usize;
            }
            #[cfg(target_endian = "big")]
            {
                return m + (diff.leading_zeros() >> 3) as usize;
            }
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
    if dist >= 8 && op + mlen + 8 <= out.len() {
        // Fast 8-byte unaligned wild-copy loop (zero memmove call overhead)
        unsafe {
            let base = out.as_mut_ptr();
            let mut s = base.add(op - dist);
            let mut d = base.add(op);
            let end = d.add(mlen);
            while d < end {
                std::ptr::copy_nonoverlapping(s, d, 8);
                s = s.add(8);
                d = d.add(8);
            }
        }
    } else if dist >= mlen {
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
    // Pre-allocate worst-case buffer once so hot loop performs zero capacity checks.
    let max_out = src.len() + (src.len() / 255) + 64;
    let mut out = Vec::<u8>::with_capacity(max_out);
    let mut op = 0usize;
    let mut table = [0u32; LZ_HASH_SIZE]; // 16 KiB stack L1-resident; stores pos + 1
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = src.len().saturating_sub(LZ_MIN_MATCH);
    let mut misses: usize = 0;
    let sp = src.as_ptr();
    let dp: *mut u8 = out.as_mut_ptr();

    unsafe {
        while ip < limit {
            let h = hash4(src, ip, LZ_HASH_BITS);
            let prev1 = *table.get_unchecked(h);
            *table.get_unchecked_mut(h) = (ip + 1) as u32;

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
            *dp.add(op) = ((tok_lit as u8) << 4) | (tok_mat as u8);
            op += 1;
            if lit_len >= 15 {
                let mut extra = lit_len - 15;
                while extra >= 255 {
                    *dp.add(op) = 255;
                    op += 1;
                    extra -= 255;
                }
                *dp.add(op) = extra as u8;
                op += 1;
            }
            std::ptr::copy_nonoverlapping(sp.add(anchor), dp.add(op), lit_len);
            op += lit_len;
            std::ptr::copy_nonoverlapping((dist as u16).to_le_bytes().as_ptr(), dp.add(op), 2);
            op += 2;
            if mlen - LZ_MIN_MATCH >= 15 {
                let mut extra = mlen - LZ_MIN_MATCH - 15;
                while extra >= 255 {
                    *dp.add(op) = 255;
                    op += 1;
                    extra -= 255;
                }
                *dp.add(op) = extra as u8;
                op += 1;
            }

            ip += mlen;
            anchor = ip;
            if ip < limit && ip >= 2 {
                *table.get_unchecked_mut(hash4(src, ip - 2, LZ_HASH_BITS)) = (ip - 1) as u32;
            }
        }

        let lit_len = src.len() - anchor;
        let tok_lit = lit_len.min(15);
        *dp.add(op) = (tok_lit as u8) << 4;
        op += 1;
        if lit_len >= 15 {
            let mut extra = lit_len - 15;
            while extra >= 255 {
                *dp.add(op) = 255;
                op += 1;
                extra -= 255;
            }
            *dp.add(op) = extra as u8;
            op += 1;
        }
        std::ptr::copy_nonoverlapping(sp.add(anchor), dp.add(op), lit_len);
        op += lit_len;
        out.set_len(op);
    }
    out
}

#[derive(Clone, Copy)]
struct SendMutSlice(*mut u8, usize);
unsafe impl Send for SendMutSlice {}
unsafe impl Sync for SendMutSlice {}

impl SendMutSlice {
    #[inline(always)]
    unsafe fn as_mut_slice<'a>(self) -> &'a mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.0, self.1) }
    }
}

fn decompress_lz_block_into(src: &[u8], out: &mut [u8]) -> Result<(), String> {
    let expected_len = out.len();
    let mut op = 0usize;
    let mut ip = 0usize;
    let slen = src.len();
    let sp = src.as_ptr();
    let dp = out.as_mut_ptr();

    while ip < slen {
        // Zero-branch LZ4-style 16-byte wild-copy fast loop for short literals + matches
        while ip + 24 <= slen && op + 40 <= expected_len {
            let token = unsafe { *sp.add(ip) };
            let lit_len = (token >> 4) as usize;
            let mat_nib = (token & 0x0f) as usize;
            if lit_len < 15 && mat_nib < 15 {
                let lit_ip = ip + 1;
                unsafe {
                    std::ptr::copy_nonoverlapping(sp.add(lit_ip), dp.add(op), 16);
                }
                let next_op = op + lit_len;
                let off_ip = lit_ip + lit_len;
                let dist = u16::from_le_bytes(unsafe { [*sp.add(off_ip), *sp.add(off_ip + 1)] }) as usize;
                if dist >= 16 && dist <= next_op {
                    let mlen = mat_nib + LZ_MIN_MATCH;
                    unsafe {
                        let msrc = dp.add(next_op - dist);
                        let mdst = dp.add(next_op);
                        std::ptr::copy_nonoverlapping(msrc, mdst, 16);
                        if mlen > 16 {
                            std::ptr::copy_nonoverlapping(msrc.add(16), mdst.add(16), 8);
                        }
                    }
                    ip = off_ip + 2;
                    op = next_op + mlen;
                    continue;
                }
            }
            break;
        }
        if ip >= slen {
            break;
        }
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
        copy_match_fast(out, op, dist, mlen);
        op += mlen;
    }
    if op != expected_len {
        return Err(format!("decompressed length mismatch: got {op}, expected {expected_len}"));
    }
    Ok(())
}

fn decompress_lz_block(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expected_len);
    #[allow(clippy::uninit_vec)]
    unsafe {
        out.set_len(expected_len);
    }
    decompress_lz_block_into(src, &mut out)?;
    Ok(out)
}

/// Zero-spawn-overhead persistent work-stealing thread pool (reentrant-safe, lock-free slot writes).
struct WorkJob {
    run_one: fn(*const (), usize) -> bool,
    ctx: usize,
    len: usize,
    next: *const std::sync::atomic::AtomicUsize,
    done: *const std::sync::atomic::AtomicUsize,
    aborted: *const std::sync::atomic::AtomicBool,
}

struct PoolState {
    epoch: u64,
    job: Option<WorkJob>,
    active_workers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

struct PersistentPool {
    dispatch_lock: std::sync::Mutex<()>,
    state: std::sync::Arc<(std::sync::Mutex<PoolState>, std::sync::Condvar)>,
}

unsafe impl Send for WorkJob {}
unsafe impl Sync for WorkJob {}

impl PersistentPool {
    fn global() -> &'static Self {
        static POOL: std::sync::OnceLock<PersistentPool> = std::sync::OnceLock::new();
        POOL.get_or_init(|| {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 16)
                .saturating_sub(1);
            let active_workers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let state = std::sync::Arc::new((
                std::sync::Mutex::new(PoolState {
                    epoch: 0,
                    job: None,
                    active_workers: std::sync::Arc::clone(&active_workers),
                }),
                std::sync::Condvar::new(),
            ));
            for _ in 0..workers {
                let st = std::sync::Arc::clone(&state);
                let act = std::sync::Arc::clone(&active_workers);
                let _ = std::thread::Builder::new().name("kaon-worker".into()).spawn(move || {
                    IN_POOL_WORKER.with(|f| f.set(true));
                    struct ActiveGuard<'a>(&'a std::sync::atomic::AtomicUsize);
                    impl Drop for ActiveGuard<'_> {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, std::sync::atomic::Ordering::Release);
                        }
                    }
                    let mut seen_epoch = 0u64;
                    loop {
                        let (run_one, ctx, len, next_ptr, done_ptr, aborted_ptr) = {
                            let mut guard = st.0.lock().unwrap_or_else(|e| e.into_inner());
                            while guard.epoch == seen_epoch || guard.job.is_none() {
                                guard = st.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                            }
                            seen_epoch = guard.epoch;
                            act.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            let j = guard.job.as_ref().unwrap();
                            (j.run_one, j.ctx, j.len, j.next, j.done, j.aborted)
                        };
                        let _active_guard = ActiveGuard(&act);
                        let next = unsafe { &*next_ptr };
                        let done = unsafe { &*done_ptr };
                        let aborted = unsafe { &*aborted_ptr };
                        loop {
                            if aborted.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= len {
                                break;
                            }
                            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                run_one(ctx as *const (), idx)
                            }));
                            done.fetch_add(1, std::sync::atomic::Ordering::Release);
                            if !matches!(ok, Ok(true)) {
                                aborted.store(true, std::sync::atomic::Ordering::Release);
                                break;
                            }
                        }
                    }
                });
            }
            PersistentPool {
                dispatch_lock: std::sync::Mutex::new(()),
                state,
            }
        })
    }
}

std::thread_local! {
    static IN_POOL_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Bounded adaptive work-stealing parallel map backed by a persistent thread pool
/// (zero OS thread spawn latency, lock-free per-slot writes, reentrant-safe, panic-safe).
pub fn parallel_map_bounded<T: Sync, R: Send, F: Fn(&T) -> R + Sync>(items: &[T], f: F) -> Vec<R> {
    let len = items.len();
    if len <= 1 || IN_POOL_WORKER.with(|c| c.get()) {
        return items.iter().map(f).collect();
    }
    let pool = PersistentPool::global();
    let _serial = pool.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());

    use std::any::Any;
    use std::cell::UnsafeCell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Ctx<'a, T, R, F> {
        items: &'a [T],
        slots: &'a [UnsafeCell<Option<R>>],
        f: &'a F,
        aborted: &'a AtomicBool,
        panic: &'a Mutex<Option<Box<dyn Any + Send>>>,
    }
    fn trampoline<T: Sync, R: Send, F: Fn(&T) -> R + Sync>(raw: *const (), idx: usize) -> bool {
        let ctx = unsafe { &*(raw as *const Ctx<'_, T, R, F>) };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (ctx.f)(&ctx.items[idx]))) {
            Ok(val) => {
                unsafe { (*ctx.slots[idx].get()) = Some(val) };
                true
            }
            Err(payload) => {
                ctx.aborted.store(true, Ordering::Release);
                let mut slot = ctx.panic.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(payload);
                }
                false
            }
        }
    }

    struct JobGuard<'a> {
        pool: &'a PersistentPool,
        active: std::sync::Arc<AtomicUsize>,
    }
    impl Drop for JobGuard<'_> {
        fn drop(&mut self) {
            {
                let mut guard = self.pool.state.0.lock().unwrap_or_else(|e| e.into_inner());
                guard.job = None;
            }
            let mut spins = 0u32;
            while self.active.load(Ordering::Acquire) > 0 {
                if spins < 256 {
                    std::hint::spin_loop();
                    spins += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        }
    }

    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let aborted = AtomicBool::new(false);
    let panic_slot: Mutex<Option<Box<dyn Any + Send>>> = Mutex::new(None);
    let slots: Vec<UnsafeCell<Option<R>>> = (0..len).map(|_| UnsafeCell::new(None)).collect();
    let ctx = Ctx {
        items,
        slots: &slots,
        f: &f,
        aborted: &aborted,
        panic: &panic_slot,
    };

    // Declared after all job locals so Drop clears `guard.job` and drains workers before locals drop.
    let job_guard = {
        let mut guard = pool.state.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.epoch = guard.epoch.wrapping_add(1);
        guard.job = Some(WorkJob {
            run_one: trampoline::<T, R, F>,
            ctx: (&ctx as *const Ctx<'_, T, R, F>) as usize,
            len,
            next: &next as *const AtomicUsize,
            done: &done as *const AtomicUsize,
            aborted: &aborted as *const AtomicBool,
        });
        let active = std::sync::Arc::clone(&guard.active_workers);
        pool.state.1.notify_all();
        JobGuard { pool, active }
    };

    // Calling thread participates as worker #0
    loop {
        if aborted.load(Ordering::Acquire) {
            break;
        }
        let idx = next.fetch_add(1, Ordering::Relaxed);
        if idx >= len {
            break;
        }
        let ok = trampoline::<T, R, F>((&ctx as *const Ctx<'_, T, R, F>) as *const (), idx);
        done.fetch_add(1, Ordering::Release);
        if !ok {
            break;
        }
    }

    // Wait for all items to complete (or an abort), clear job under lock, then drain active workers
    let mut spins = 0u32;
    while !aborted.load(Ordering::Acquire) && done.load(Ordering::Acquire) < len {
        if spins < 256 {
            std::hint::spin_loop();
            spins += 1;
        } else {
            std::thread::yield_now();
        }
    }
    drop(job_guard);

    if let Some(payload) = panic_slot.into_inner().unwrap_or_else(|e| e.into_inner()) {
        std::panic::resume_unwind(payload);
    }

    slots.into_iter().map(|c| c.into_inner().expect("parallel_map_bounded slot missing")).collect()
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
            let mut out: Vec<u8> = Vec::with_capacity(expected_len);
            #[allow(clippy::uninit_vec)]
            unsafe {
                out.set_len(expected_len);
            }
            let base_ptr = out.as_mut_ptr();
            let jobs: Vec<(SendMutSlice, u8, &[u8])> = descs
                .into_iter()
                .map(|(off, orig, mode, slice)| (SendMutSlice(unsafe { base_ptr.add(off) }, orig), mode, slice))
                .collect();
            let results: Vec<Result<(), String>> = parallel_map_bounded(&jobs, |&(dst_slice, mode, slice)| {
                let dst = unsafe { dst_slice.as_mut_slice() };
                match mode {
                    0 => {
                        if slice.len() != dst.len() {
                            Err("raw LZ block length mismatch".into())
                        } else {
                            dst.copy_from_slice(slice);
                            Ok(())
                        }
                    }
                    1 => decompress_lz_block_into(slice, dst),
                    _ => Err("unknown LZ block mode".into()),
                }
            });
            for res in results {
                res?;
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

    // Thread-local reusable backward buffer (zero heap allocs & zero page-fault zero-fill per block).
    std::thread_local! {
        static RANS_SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let cap = src.len() * 2 + 64;
    RANS_SCRATCH.with(|cell| {
        let mut back_buf = cell.borrow_mut();
        if back_buf.capacity() < cap {
            back_buf.clear();
            back_buf.reserve(cap);
        }
        // SAFETY: `back_buf.capacity() >= cap` is guaranteed above; `encode_one` writes downward from `cap`.
        unsafe { back_buf.set_len(cap); }
        let mut wp = cap;
        let mut states = [RANS_L; 8];
        let bp = back_buf.as_mut_ptr();
        let sp = src.as_ptr();

        #[inline(always)]
        unsafe fn encode_one(
            sym: usize,
            state: &mut u32,
            freqs: &[u16; 256],
            cum: &[u16; 256],
            rcp: &[u64; 256],
            x_max_tbl: &[u32; 256],
            bp: *mut u8,
            wp: &mut usize,
        ) {
            unsafe {
                let f = *freqs.get_unchecked(sym) as u32;
                let c = *cum.get_unchecked(sym) as u32;
                let mut x = *state;
                let x_max = *x_max_tbl.get_unchecked(sym);
                while x >= x_max {
                    *wp -= 1;
                    *bp.add(*wp) = (x & 0xFF) as u8;
                    x >>= 8;
                }
                let mut q = ((x as u64).wrapping_mul(*rcp.get_unchecked(sym)) >> 32) as u32;
                let mut r = x.wrapping_sub(q.wrapping_mul(f));
                if r >= f {
                    q += 1;
                    r -= f;
                }
                *state = (q << RANS_BITS) + r + c;
            }
        }

        let rem_start = src.len() & !7;
        unsafe {
            for idx in (rem_start..src.len()).rev() {
                let lane = idx & 7;
                let sym = *sp.add(idx) as usize;
                encode_one(sym, states.get_unchecked_mut(lane), &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
            }
            // Unrolled 8-lane backward encode loop (lanes 7..=0 in register order)
            let mut base = rem_start;
            while base >= 8 {
                base -= 8;
                encode_one(*sp.add(base + 7) as usize, &mut states[7], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base + 6) as usize, &mut states[6], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base + 5) as usize, &mut states[5], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base + 4) as usize, &mut states[4], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base + 3) as usize, &mut states[3], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base + 2) as usize, &mut states[2], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base + 1) as usize, &mut states[1], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
                encode_one(*sp.add(base) as usize, &mut states[0], &freqs, &cum, &rcp, &x_max_tbl, bp, &mut wp);
            }
        }

        let payload = &back_buf[wp..];
        let header_est = 1 + 2 + unique * 3 + 32;
        if header_est + payload.len() >= src.len() {
            return None;
        }

        let mut out = Vec::with_capacity(header_est + payload.len());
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
        out.extend_from_slice(payload);
        Some(out)
    })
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
                if f >= RANS_M as usize {
                    return Err("corrupt rANS symbol frequency".into());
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
            let mut out: Vec<u8> = Vec::with_capacity(expected_len);
            // SAFETY: every byte in `0..expected_len` is written below before `out` is returned.
            unsafe { out.set_len(expected_len); }
            let mut ip = pos;
            let slen = src.len();

            let full_groups = expected_len / 8;
            let sp = src.as_ptr();
            let lp = lut.as_ptr();
            let dp = out.as_mut_ptr();
            for g in 0..full_groups {
                let base = g * 8;
                if ip + 16 <= slen {
                    // Branchless 8-lane unrolled refill fast path (zero bounds checks, cmov refill)
                    unsafe {
                        let out_p = dp.add(base);
                        for lane in 0..8 {
                            let x = *states.get_unchecked(lane);
                            let e = *lp.add((x & mask) as usize);
                            *out_p.add(lane) = e as u8;
                            let f = (e >> 8) & 0xFFF;
                            let rem = e >> 20;
                            let mut nx = f.wrapping_mul(x >> RANS_BITS).wrapping_add(rem);
                            let need1 = (nx < RANS_L) as usize;
                            let b1 = *sp.add(ip) as u32;
                            nx = if need1 != 0 { (nx << 8) | b1 } else { nx };
                            ip += need1;
                            let need2 = (nx < RANS_L) as usize;
                            let b2 = *sp.add(ip) as u32;
                            nx = if need2 != 0 { (nx << 8) | b2 } else { nx };
                            ip += need2;
                            *states.get_unchecked_mut(lane) = nx;
                        }
                    }
                } else {
                    let dst = &mut out[base..base + 8];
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
    if ip + 4 <= work.len() && best_len < 32 {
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

    struct DeepEncScratch {
        buckets: Vec<[u32; 4]>,
        tokens: Vec<u8>,
        literals: Vec<u8>,
        off_codes: Vec<u8>,
        extras: Vec<u8>,
    }
    std::thread_local! {
        static DEEP_SCRATCH: std::cell::RefCell<Option<DeepEncScratch>> = const { std::cell::RefCell::new(None) };
    }
    let mut scratch = DEEP_SCRATCH.with(|cell| {
        cell.borrow_mut().take().unwrap_or_else(|| DeepEncScratch {
            buckets: vec![[0u32; 4]; DEEP_BUCKETS],
            tokens: Vec::with_capacity(work.len() / 8),
            literals: Vec::with_capacity(work.len() / 2),
            off_codes: Vec::with_capacity(work.len() / 8),
            extras: Vec::with_capacity(work.len() / 32),
        })
    });
    if scratch.buckets.len() != DEEP_BUCKETS {
        scratch.buckets.resize(DEEP_BUCKETS, [0u32; 4]);
    } else {
        scratch.buckets.fill([0u32; 4]);
    }
    scratch.tokens.clear();
    scratch.literals.clear();
    scratch.off_codes.clear();
    scratch.extras.clear();
    let buckets = &mut scratch.buckets;
    let tokens = &mut scratch.tokens;
    let literals = &mut scratch.literals;
    let off_codes = &mut scratch.off_codes;
    let extras = &mut scratch.extras;
    let mut off_bits = BitWriter::with_capacity(work.len() / 6);
    let mut rep = [1usize, 4usize, 8usize];
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = work.len().saturating_sub(4);
    let mut misses: usize = 0;

    while ip < limit {
        let (mut best_dist, mut best_len, best_score) = find_best_match(work, ip, buckets, &rep);
        insert_hash(buckets, work, ip);

        if best_len < DEEP_MIN_MATCH {
            misses += 1;
            ip += 1 + (misses >> 5).min(16);
            continue;
        }
        misses = 0;

        // Cost-scored lazy matching at `ip + 1` (skip when current match is already >= 24 bytes)
        if ip + 1 < limit && best_len < 24 {
            let (d2, l2, s2) = find_best_match(work, ip + 1, buckets, &rep);
            if l2 >= DEEP_MIN_MATCH && s2 > best_score + 6 {
                insert_hash(buckets, work, ip + 1);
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
            write_ext_len(extras, lit_len - 15);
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
            write_ext_len(extras, best_len - DEEP_MIN_MATCH - 15);
        }

        let next_ip = ip + best_len;
        // Sparse hash updates inside matched region for better future match density
        if next_ip < limit {
            if ip + 1 < next_ip {
                insert_hash(buckets, work, ip + 1);
            }
            if next_ip >= 2 && next_ip - 2 > ip + 1 {
                insert_hash(buckets, work, next_ip - 2);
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
        write_ext_len(extras, lit_len - 15);
    }
    literals.extend_from_slice(&work[anchor..]);

    let raw_bits = off_bits.finish();

    let mut deep_out = Vec::with_capacity(block.len() / 2 + 64);
    deep_out.push(2); // block mode = SPLIT-LZ77 + RepeatOff + rANS8
    deep_out.push(filter as u8);
    write_substream(&mut deep_out, tokens);
    write_substream(&mut deep_out, literals);
    write_substream(&mut deep_out, off_codes);
    write_substream(&mut deep_out, extras);
    DEEP_SCRATCH.with(|cell| { *cell.borrow_mut() = Some(scratch); });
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

fn decompress_deep_block_into(src: &[u8], out: &mut [u8]) -> Result<(), String> {
    let expected_len = out.len();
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
            out.copy_from_slice(body);
            Ok(())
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
                copy_match_fast(out, op, dist, mlen);
                op += mlen;
            }
            if op != expected_len {
                return Err(format!("deep block length mismatch: got {op}, expected {expected_len}"));
            }
            match filter {
                0 => Ok(()),
                1 => {
                    bcj_x86_decode(out);
                    Ok(())
                }
                2 => {
                    let dec = shuffle4_decode(out);
                    out.copy_from_slice(&dec);
                    Ok(())
                }
                3 => {
                    let dec = shuffle4_delta_decode(out);
                    out.copy_from_slice(&dec);
                    Ok(())
                }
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

/// Parallel multi-block `KAON-DEEP` decompressor (zero-copy direct-slice parallel decode).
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
        let off = total_orig;
        total_orig = total_orig.checked_add(orig).ok_or_else(|| "deep total length overflow".to_string())?;
        if total_orig > expected_len {
            return Err("deep container exceeds expected length".into());
        }
        descriptors.push((off, orig, &src[pos..pos + comp]));
        pos += comp;
    }
    if total_orig != expected_len {
        return Err("deep container total length mismatch".into());
    }

    let mut out: Vec<u8> = Vec::with_capacity(expected_len);
    #[allow(clippy::uninit_vec)]
    unsafe {
        out.set_len(expected_len);
    }
    let base_ptr = out.as_mut_ptr();
    let jobs: Vec<(SendMutSlice, &[u8])> = descriptors
        .into_iter()
        .map(|(off, orig, slice)| (SendMutSlice(unsafe { base_ptr.add(off) }, orig), slice))
        .collect();
    let results: Vec<Result<(), String>> = parallel_map_bounded(&jobs, |&(dst_slice, slice)| {
        let dst = unsafe { dst_slice.as_mut_slice() };
        decompress_deep_block_into(slice, dst)
    });
    for res in results {
        res?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// KCAS v3 Container Encoding / Decoding
// ---------------------------------------------------------------------------

/// Returns true for file extensions whose payloads are already compressed/encrypted.
#[inline]
pub fn is_already_compressed_ext(path: &str) -> bool {
    let Some(ext) = path.rsplit('.').next() else { return false };
    let mut buf = [0u8; 8];
    if ext.len() > buf.len() {
        return false;
    }
    for (i, &b) in ext.as_bytes().iter().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    matches!(
        &buf[..ext.len()],
        b"png"
            | b"jpg"
            | b"jpeg"
            | b"webp"
            | b"avif"
            | b"jxl"
            | b"zip"
            | b"gz"
            | b"zst"
            | b"xz"
            | b"bz2"
            | b"lz4"
            | b"br"
            | b"7z"
            | b"rar"
            | b"mp4"
            | b"mkv"
            | b"webm"
            | b"mp3"
            | b"ogg"
            | b"opus"
            | b"flac"
            | b"aac"
            | b"woff"
            | b"woff2"
            | b"ktx2"
            | b"dds"
            | b"pdf"
            | b"jar"
            | b"apk"
            | b"tgz"
    )
}

/// Fast zero-alloc 2 KiB sampled byte-distribution check to detect already-compressed /
/// high-entropy blobs and bypass LZ/rANS compression immediately.
#[inline]
pub fn is_incompressible_sample(raw: &[u8]) -> bool {
    if raw.len() < 1024 {
        return false;
    }
    let mut hist = [0u16; 256];
    let sample_len = if raw.len() <= 2048 {
        for &b in raw {
            hist[b as usize] += 1;
        }
        raw.len()
    } else {
        for &b in &raw[..1024] {
            hist[b as usize] += 1;
        }
        let mid = raw.len() / 2;
        for &b in &raw[mid..mid + 1024] {
            hist[b as usize] += 1;
        }
        2048
    };
    let mut unique = 0usize;
    let mut max_cnt = 0usize;
    for &c in &hist {
        if c > 0 {
            unique += 1;
            if (c as usize) > max_cnt {
                max_cnt = c as usize;
            }
        }
    }
    unique >= 245 && max_cnt * 2048 < 24 * sample_len
}

/// Encodes a payload into a checksummed `KCAS` v3 container using the selected `CompressionProfile`.
pub fn encode_kcas_profile(raw: &[u8], profile: CompressionProfile) -> Vec<u8> {
    let checksum = khash64(raw);
    let (codec, body) = if raw.len() < 64
        || profile == CompressionProfile::Off
        || (profile == CompressionProfile::Auto && is_incompressible_sample(raw))
    {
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
    // KAON-DEEP can compress zero-filled 512 KiB blocks to ~100 bytes (>5000x ratio),
    // so keep a generous ratio floor + hard 1 GiB cap to guard against corrupt headers.
    const MAX_KCAS_DECOMPRESSED: usize = 1024 * 1024 * 1024;
    if codec != CODEC_RAW
        && (orig_len > MAX_KCAS_DECOMPRESSED
            || orig_len > body.len().saturating_mul(16 * 1024).max(16 * 1024 * 1024))
    {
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

fn temp_path(dst: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{dst}.tmp.{}.{seq}", std::process::id())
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
        use std::fmt::Write as _;
        let est = 48 + inputs.iter().map(|(p, _)| p.len() + 18).sum::<usize>() + outputs.iter().map(|o| o.len() + 1).sum::<usize>();
        let mut s = String::with_capacity(est);
        let _ = writeln!(s, "kaon-cas-v4:{cmd_hash:016x}");
        for (p, h) in inputs {
            let _ = writeln!(s, "{p}:{h:016x}");
        }
        s.push_str("--outs--\n");
        for o in outputs {
            s.push_str(o);
            s.push('\n');
        }
        sha1(&s)
    }

    fn blob_path(&self, key: &str) -> String {
        let shard = if key.len() >= 2 && key.is_char_boundary(2) {
            &key[..2]
        } else {
            "00"
        };
        format!("{}/{shard}/{key}.kcas", self.dir)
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
        let all_compressed = !files.is_empty() && files.iter().all(|(rel, _)| is_already_compressed_ext(rel));
        let use_compress = self.compress && !all_compressed;
        if use_compress && raw.len() >= FASTCDC_MAX {
            let _ = self.put_chunked(key, &raw)?;
            return Ok(());
        }
        let encoded = encode_kcas(&raw, use_compress);
        let dst = self.blob_path(key);
        let parent = dirname(&dst);
        if !parent.is_empty() {
            let _ = mkdir(parent);
        }
        let tmp = temp_path(&dst);
        fs::write(&tmp, &encoded).map_err(|e| format!("CAS write {tmp}: {e}"))?;
        let _ = fs::rename(&tmp, &dst);
        let _ = fs::remove_file(&tmp);
        Ok(())
    }

    pub fn restore_bundle(&self, key: &str, build_dir: &str) -> Option<HashMap<String, usize>> {
        let path = self.blob_path(key);
        let data = fs::read(&path).ok()?;
        let raw = decode_kcas(&data).ok()?;
        let raw = if raw.starts_with(b"KCDC1\0\0\0") {
            self.get_chunked(key)?
        } else {
            raw
        };
        if raw.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(raw[0..4].try_into().ok()?) as usize;
        let mut pos = 4usize;
        if count > (raw.len() - pos) / 12 {
            return None;
        }
        let mut restored = HashMap::with_capacity(count.min(4096));
        for _ in 0..count {
            let head_end = pos.checked_add(4)?;
            if head_end > raw.len() {
                return None;
            }
            let head = u32::from_le_bytes(raw[pos..head_end].try_into().ok()?);
            let (rlen, executable) = ((head & !EXECUTABLE) as usize, head & EXECUTABLE != 0);
            pos = head_end;
            let rel_end = pos.checked_add(rlen)?;
            let blen_end = rel_end.checked_add(8)?;
            if blen_end > raw.len() {
                return None;
            }
            let rel = std::str::from_utf8(&raw[pos..rel_end]).ok()?;
            pos = rel_end;
            let blen_u64 = u64::from_le_bytes(raw[pos..blen_end].try_into().ok()?);
            let blen = usize::try_from(blen_u64).ok()?;
            pos = blen_end;
            let data_end = pos.checked_add(blen)?;
            if data_end > raw.len() {
                return None;
            }
            let bytes = &raw[pos..data_end];
            pos = data_end;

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

    /// Stores `data` using FastCDC content-defined chunking + KCAS v3 per-chunk compression.
    /// Identical chunks across shifted builds, PCHs, or archives are written once and shared.
    pub fn put_chunked(&self, manifest_key: &str, data: &[u8]) -> Result<ChunkedPutStats, String> {
        let chunks = fastcdc_chunk(data);
        let mut new_chunks = 0usize;
        let mut reused_chunks = 0usize;
        let mut stored_bytes = 0usize;

        let mut manifest = Vec::with_capacity(20 + chunks.len() * 12);
        manifest.extend_from_slice(b"KCDC1\0\0\0");
        manifest.extend_from_slice(&(data.len() as u64).to_le_bytes());
        manifest.extend_from_slice(&(chunks.len() as u32).to_le_bytes());

        for c in &chunks {
            let chunk_key = format!("cdc_{:016x}_{:08x}", c.hash, c.len);
            let chunk_path = self.blob_path(&chunk_key);
            if Path::new(&chunk_path).is_file() {
                reused_chunks += 1;
            } else {
                let encoded = encode_kcas_profile(&data[c.offset..c.offset + c.len], CompressionProfile::Auto);
                stored_bytes += encoded.len();
                let parent = dirname(&chunk_path);
                if !parent.is_empty() {
                    mkdir(parent)?;
                }
                let tmp = temp_path(&chunk_path);
                fs::write(&tmp, &encoded).map_err(|e| format!("write {tmp}: {e}"))?;
                let _ = fs::rename(&tmp, &chunk_path);
                let _ = fs::remove_file(&tmp);
                new_chunks += 1;
            }
            manifest.extend_from_slice(&c.hash.to_le_bytes());
            manifest.extend_from_slice(&(c.len as u32).to_le_bytes());
        }

        let mpath = self.blob_path(manifest_key);
        let mparent = dirname(&mpath);
        if !mparent.is_empty() {
            mkdir(mparent)?;
        }
        let m_enc = encode_kcas_profile(&manifest, CompressionProfile::Fast);
        stored_bytes += m_enc.len();
        let mtmp = temp_path(&mpath);
        fs::write(&mtmp, &m_enc).map_err(|e| format!("write {mtmp}: {e}"))?;
        let _ = fs::rename(&mtmp, &mpath);
        let _ = fs::remove_file(&mtmp);

        Ok(ChunkedPutStats {
            total_bytes: data.len(),
            chunks: chunks.len(),
            new_chunks,
            reused_chunks,
            stored_bytes,
        })
    }

    /// Reassembles a FastCDC chunked artifact stored by [`CasStore::put_chunked`], verifying
    /// every chunk's 64-bit hash and total byte length.
    pub fn get_chunked(&self, manifest_key: &str) -> Option<Vec<u8>> {
        let mdata = fs::read(self.blob_path(manifest_key)).ok()?;
        let manifest = decode_kcas(&mdata).ok()?;
        if manifest.len() < 20 || &manifest[0..8] != b"KCDC1\0\0\0" {
            return None;
        }
        let orig_len = usize::try_from(u64::from_le_bytes(manifest[8..16].try_into().ok()?)).ok()?;
        let count = u32::from_le_bytes(manifest[16..20].try_into().ok()?) as usize;
        if manifest.len() != 20usize.checked_add(count.checked_mul(12)?)? {
            return None;
        }
        let mut expected_total = 0usize;
        let mut out = Vec::with_capacity(orig_len.min(64 * 1024 * 1024));
        for i in 0..count {
            let base = 20usize.checked_add(i.checked_mul(12)?)?;
            let h = u64::from_le_bytes(manifest[base..base + 8].try_into().ok()?);
            let len = u32::from_le_bytes(manifest[base + 8..base + 12].try_into().ok()?) as usize;
            expected_total = expected_total.checked_add(len)?;
            if expected_total > orig_len {
                return None;
            }
            let chunk_key = format!("cdc_{h:016x}_{len:08x}");
            let cdata = fs::read(self.blob_path(&chunk_key)).ok()?;
            let raw = decode_kcas(&cdata).ok()?;
            if raw.len() != len || khash64(&raw) != h {
                return None;
            }
            out.extend_from_slice(&raw);
        }
        if out.len() != orig_len {
            return None;
        }
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// FastCDC Content-Defined Chunking (Normalized Gear Rolling Hash)
// ---------------------------------------------------------------------------

pub const FASTCDC_MIN: usize = 4 * 1024;
pub const FASTCDC_AVG: usize = 16 * 1024;
pub const FASTCDC_MAX: usize = 64 * 1024;

// Normalized chunking masks: stricter (15-bit) before avg, relaxed (13-bit) after avg
// to tighten chunk-size variance while preserving shift invariance.
const FASTCDC_MASK_S: u64 = 0x0000_D903_0353_0000; // 15 set bits
const FASTCDC_MASK_L: u64 = 0x0000_D900_0353_0000; // 13 set bits

const fn build_gear_table() -> [u64; 256] {
    let mut lut = [0u64; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut z = (i as u64).wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        lut[i] = z ^ (z >> 31);
        i += 1;
    }
    lut
}

static FASTCDC_GEAR: [u64; 256] = build_gear_table();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FastCdcChunk {
    pub offset: usize,
    pub len: usize,
    pub hash: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkedPutStats {
    pub total_bytes: usize,
    pub chunks: usize,
    pub new_chunks: usize,
    pub reused_chunks: usize,
    pub stored_bytes: usize,
}

/// Splits `data` into content-defined chunks using Normalized FastCDC (Gear rolling hash).
/// Inserting or deleting bytes at the start of a large file only changes the local chunk boundary;
/// downstream chunk hashes remain identical for sub-file CAS deduplication.
pub fn fastcdc_chunk(data: &[u8]) -> Vec<FastCdcChunk> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::with_capacity((data.len() / FASTCDC_AVG) + 1);
    let mut pos = 0usize;
    let total = data.len();

    while pos < total {
        let rem = total - pos;
        let len = if rem <= FASTCDC_MIN {
            rem
        } else {
            let max_end = rem.min(FASTCDC_MAX);
            let norm_end = rem.min(FASTCDC_AVG);
            let slice = &data[pos..pos + max_end];
            let mut fp = 0u64;
            let mut i = FASTCDC_MIN;
            let mut cut = max_end;

            // 4x unrolled Normalized FastCDC Gear loop for multi-GiB/s throughput
            while i + 4 <= norm_end {
                let b0 = slice[i] as usize;
                let b1 = slice[i + 1] as usize;
                let b2 = slice[i + 2] as usize;
                let b3 = slice[i + 3] as usize;
                fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b0]);
                if (fp & FASTCDC_MASK_S) == 0 { cut = i + 1; break; }
                fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b1]);
                if (fp & FASTCDC_MASK_S) == 0 { cut = i + 2; break; }
                fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b2]);
                if (fp & FASTCDC_MASK_S) == 0 { cut = i + 3; break; }
                fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b3]);
                if (fp & FASTCDC_MASK_S) == 0 { cut = i + 4; break; }
                i += 4;
            }
            if cut == max_end {
                while i < norm_end {
                    fp = (fp << 1).wrapping_add(FASTCDC_GEAR[slice[i] as usize]);
                    if (fp & FASTCDC_MASK_S) == 0 { cut = i + 1; break; }
                    i += 1;
                }
            }
            if cut == max_end {
                while i + 4 <= max_end {
                    let b0 = slice[i] as usize;
                    let b1 = slice[i + 1] as usize;
                    let b2 = slice[i + 2] as usize;
                    let b3 = slice[i + 3] as usize;
                    fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b0]);
                    if (fp & FASTCDC_MASK_L) == 0 { cut = i + 1; break; }
                    fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b1]);
                    if (fp & FASTCDC_MASK_L) == 0 { cut = i + 2; break; }
                    fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b2]);
                    if (fp & FASTCDC_MASK_L) == 0 { cut = i + 3; break; }
                    fp = (fp << 1).wrapping_add(FASTCDC_GEAR[b3]);
                    if (fp & FASTCDC_MASK_L) == 0 { cut = i + 4; break; }
                    i += 4;
                }
            }
            if cut == max_end {
                while i < max_end {
                    fp = (fp << 1).wrapping_add(FASTCDC_GEAR[slice[i] as usize]);
                    if (fp & FASTCDC_MASK_L) == 0 { cut = i + 1; break; }
                    i += 1;
                }
            }
            cut
        };

        let hash = khash64(&data[pos..pos + len]);
        chunks.push(FastCdcChunk { offset: pos, len, hash });
        pos += len;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcdc_shift_invariance_and_chunked_cas_dedup() {
        let mut buf = Vec::with_capacity(200 * 1024);
        let mut x: u64 = 0xCAFE_BABE_1234_5678;
        for _ in 0..(200 * 1024) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            buf.push((x >> 56) as u8);
        }
        let c1 = fastcdc_chunk(&buf);
        assert!(c1.len() >= 4);
        let covered: usize = c1.iter().map(|c| c.len).sum();
        assert_eq!(covered, buf.len());

        // Prepend 137 bytes (shift every subsequent byte offset): FastCDC must resynchronize.
        let mut shifted = vec![0xA5u8; 137];
        shifted.extend_from_slice(&buf);
        let c2 = fastcdc_chunk(&shifted);
        let h1: std::collections::HashSet<u64> = c1.iter().map(|c| c.hash).collect();
        let shared = c2.iter().filter(|c| h1.contains(&c.hash)).count();
        assert!(
            shared * 2 >= c1.len(),
            "FastCDC shift-invariance too low: {shared}/{} chunks reused",
            c1.len()
        );

        let dir = crate::util::slashes(
            &std::env::temp_dir()
                .join(format!("kaon-fastcdc-test-{}", std::process::id()))
                .to_string_lossy(),
        );
        let _ = fs::remove_dir_all(&dir);
        let store = CasStore::new(dir.clone(), true);
        let s1 = store.put_chunked("artifact_v1", &buf).unwrap();
        assert_eq!(s1.new_chunks, c1.len());
        assert_eq!(s1.reused_chunks, 0);
        assert_eq!(store.get_chunked("artifact_v1").unwrap(), buf);

        let s2 = store.put_chunked("artifact_v2", &shifted).unwrap();
        assert!(s2.reused_chunks >= shared, "expected chunk dedup reuse");
        assert_eq!(store.get_chunked("artifact_v2").unwrap(), shifted);
        let _ = fs::remove_dir_all(&dir);
    }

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

    #[test]
    fn kcas_deep_zero_filled_512k_roundtrip() {
        let zeros = vec![0u8; 512 * 1024];
        let enc = encode_kcas_profile(&zeros, CompressionProfile::Deep);
        assert!(enc.len() < 1024, "expected extreme compression of zeros, got {}", enc.len());
        let dec = decode_kcas(&enc).unwrap();
        assert_eq!(dec, zeros);
    }

    #[test]
    fn rans8_rejects_tag1_freq_4096() {
        // tag=1, unique=1, sym=0, freq=4096 (would overflow 12-bit field into rem) + 32 bytes states
        let mut bad = vec![1u8, 1, 0, 0, 0x00, 0x10];
        bad.extend_from_slice(&[0u8; 32]);
        assert!(rans8_decode(&bad, 16).is_err());
    }

    #[test]
    fn blob_path_handles_short_and_non_ascii_keys() {
        let store = CasStore::new("store".into(), false);
        assert_eq!(store.blob_path(""), "store/00/.kcas");
        assert_eq!(store.blob_path("a"), "store/00/a.kcas");
        assert_eq!(store.blob_path("é"), "store/é/é.kcas");
        assert_eq!(store.blob_path("😀x"), "store/00/😀x.kcas");
        assert_eq!(store.blob_path("abcd"), "store/ab/abcd.kcas");
    }

    #[test]
    fn parallel_map_bounded_panic_safety() {
        let items: Vec<usize> = (0..16).collect();
        let res = std::panic::catch_unwind(|| {
            parallel_map_bounded(&items, |&x| {
                if x == 7 {
                    panic!("boom");
                }
                x * 2
            })
        });
        assert!(res.is_err());
        // Pool must remain usable and deadlock-free after a panic.
        let out = parallel_map_bounded(&items, |&x| x + 1);
        assert_eq!(out, (1..=16).collect::<Vec<_>>());
    }

    #[test]
    fn adaptive_kcas_bypasses_incompressible_and_compressed_exts() {
        assert!(is_already_compressed_ext("assets/hero.PNG"));
        assert!(is_already_compressed_ext("archive.tar.zst"));
        assert!(!is_already_compressed_ext("obj/main.o"));
        assert!(!is_already_compressed_ext("src/lib.cpp"));

        // Deterministic PRNG high-entropy payload should bypass compression under Auto -> CODEC_RAW.
        let mut prng = vec![0u8; 32 * 1024];
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        for b in &mut prng {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            *b = (s.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8;
        }
        assert!(is_incompressible_sample(&prng));
        let enc = encode_kcas_profile(&prng, CompressionProfile::Auto);
        let codec = u32::from_le_bytes(enc[8..12].try_into().unwrap()) & CODEC_MASK;
        assert_eq!(codec, CODEC_RAW, "high-entropy payload should bypass compression under Auto");
        assert_eq!(decode_kcas(&enc).unwrap(), prng);

        // Highly compressible text payload should NOT be flagged incompressible.
        let text = b"struct Transform { double x, y, z, w; };\n".repeat(1024);
        assert!(!is_incompressible_sample(&text));
        let enc_t = encode_kcas_profile(&text, CompressionProfile::Auto);
        let codec_t = u32::from_le_bytes(enc_t[8..12].try_into().unwrap()) & CODEC_MASK;
        assert_eq!(codec_t, CODEC_DEEP);
        assert_eq!(decode_kcas(&enc_t).unwrap(), text);
    }
}
