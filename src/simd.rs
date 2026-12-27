//! Searches text for sets of characters with the widest vectors that the machine has.
//!
//! As in Substrate, the kernels cascade: AVX-512 takes 64 bytes at a time and hands the rest to AVX2 (32), that to
//! SSE4.2 (16), and that to plain code. On ARM, NEON (16) comes first. Which one starts is found out at run time.
//!
//! All of them use the same way to look up 16 to 64 characters at once: the low half of a character picks a byte of one
//! table, the high half one of another, and the character is in the set if both have a bit in common. So any set of ASCII
//! characters costs the same, however many it has.

use std::sync::OnceLock;

pub struct ByteSet {
    /// By the low half: which high halves are in the set with it.
    low: [u8; 16],
    /// By the high half: its bit. None for what isn't ASCII, so that is in no set.
    high: [u8; 16],
}

impl ByteSet {
    pub const fn new(chars: &[u8]) -> Self {
        let mut s = ByteSet { low: [0; 16], high: [0; 16] };
        let mut i = 0;
        while i < 8 {
            s.high[i] = 1 << i;
            i += 1;
        }
        i = 0;
        while i < chars.len() {
            assert!(chars[i] < 128);
            s.low[(chars[i] & 15) as usize] |= 1 << (chars[i] >> 4);
            i += 1;
        }
        s
    }

    #[inline]
    pub fn has(&self, b: u8) -> bool {
        self.low[(b & 15) as usize] & self.high[(b >> 4) as usize] != 0
    }

    /// The first character of `text` that is in the set, or its length.
    #[inline]
    pub fn find(&self, text: &[u8]) -> usize {
        // Most are near the start, where the call would cost more than it saves.
        match text.iter().take(8).position(|b| self.has(*b)) {
            Some(i) => i,
            None if text.len() <= 8 => text.len(),
            None => 8 + (kernels().0)(&text[8..], self),
        }
    }

    /// The first character of `text` that isn't in the set, or its length.
    #[inline]
    pub fn skip(&self, text: &[u8]) -> usize {
        match text.iter().take(8).position(|b| !self.has(*b)) {
            Some(i) => i,
            None if text.len() <= 8 => text.len(),
            None => 8 + (kernels().1)(&text[8..], self),
        }
    }

    /// Whether any character in `text` belongs to this set.
    #[inline]
    pub fn has_any(&self, text: &[u8]) -> bool {
        self.find(text) < text.len()
    }
}

/// Searches for a character that is in the set, or with the second function for one that isn't.
type Kernel = fn(&[u8], &ByteSet) -> usize;

fn kernels() -> &'static (Kernel, Kernel) {
    static CHOSEN: OnceLock<(Kernel, Kernel)> = OnceLock::new();
    CHOSEN.get_or_init(|| tiers()[0].1)
}

/// The kernels that work on this machine, from the widest to the plain one.
pub(crate) fn tiers() -> Vec<(&'static str, (Kernel, Kernel))> {
    #[allow(unused_mut)]
    let mut all: Vec<(&'static str, (Kernel, Kernel))> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        let sse42 = is_x86_feature_detected!("sse4.2");
        let avx2 = sse42 && is_x86_feature_detected!("avx2");
        // SAFETY: each is only called where the machine has its instructions and those of the narrower ones.
        if avx2 && is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw") {
            all.push(("avx512", (|t, s| unsafe { x86::avx512::<false>(t, s) }, |t, s| unsafe { x86::avx512::<true>(t, s) })));
        }
        if avx2 {
            all.push(("avx2", (|t, s| unsafe { x86::avx2::<false>(t, s) }, |t, s| unsafe { x86::avx2::<true>(t, s) })));
        }
        if sse42 {
            all.push(("sse4.2", (|t, s| unsafe { x86::sse42::<false>(t, s) }, |t, s| unsafe { x86::sse42::<true>(t, s) })));
        }
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: all 64-bit ARM machines have NEON.
    all.push(("neon", (|t, s| unsafe { arm::neon::<false>(t, s) }, |t, s| unsafe { arm::neon::<true>(t, s) })));
    all.push(("scalar", (scalar::<false>, scalar::<true>)));
    all
}

#[inline]
fn scalar<const NOT: bool>(text: &[u8], set: &ByteSet) -> usize {
    text.iter().position(|b| set.has(*b) != NOT).unwrap_or(text.len())
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{ByteSet, scalar};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx512f,avx512bw")]
    pub unsafe fn avx512<const NOT: bool>(text: &[u8], set: &ByteSet) -> usize {
        let mut i = 0;
        // SAFETY: the loop stays within the text, and unaligned loads are used.
        unsafe {
            let low = _mm512_broadcast_i32x4(_mm_loadu_si128(set.low.as_ptr().cast()));
            let high = _mm512_broadcast_i32x4(_mm_loadu_si128(set.high.as_ptr().cast()));
            let half = _mm512_set1_epi8(15);
            while i + 64 <= text.len() {
                let v = _mm512_loadu_si512(text.as_ptr().add(i).cast());
                let l = _mm512_shuffle_epi8(low, _mm512_and_si512(v, half));
                let h = _mm512_shuffle_epi8(high, _mm512_and_si512(_mm512_srli_epi16::<4>(v), half));
                let hit = _mm512_test_epi8_mask(l, h);
                let hit = if NOT { !hit } else { hit };
                if hit != 0 {
                    return i + hit.trailing_zeros() as usize;
                }
                i += 64;
            }
            i + avx2::<NOT>(&text[i..], set)
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn avx2<const NOT: bool>(text: &[u8], set: &ByteSet) -> usize {
        let mut i = 0;
        // SAFETY: as above.
        unsafe {
            let low = _mm256_broadcastsi128_si256(_mm_loadu_si128(set.low.as_ptr().cast()));
            let high = _mm256_broadcastsi128_si256(_mm_loadu_si128(set.high.as_ptr().cast()));
            let half = _mm256_set1_epi8(15);
            while i + 32 <= text.len() {
                let v = _mm256_loadu_si256(text.as_ptr().add(i).cast());
                let l = _mm256_shuffle_epi8(low, _mm256_and_si256(v, half));
                let h = _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi16::<4>(v), half));
                let none = _mm256_cmpeq_epi8(_mm256_and_si256(l, h), _mm256_setzero_si256());
                let miss = _mm256_movemask_epi8(none) as u32;
                let hit = if NOT { miss } else { !miss };
                if hit != 0 {
                    return i + hit.trailing_zeros() as usize;
                }
                i += 32;
            }
            i + sse42::<NOT>(&text[i..], set)
        }
    }

    #[target_feature(enable = "sse4.2")]
    pub unsafe fn sse42<const NOT: bool>(text: &[u8], set: &ByteSet) -> usize {
        let mut i = 0;
        // SAFETY: as above.
        unsafe {
            let low = _mm_loadu_si128(set.low.as_ptr().cast());
            let high = _mm_loadu_si128(set.high.as_ptr().cast());
            let half = _mm_set1_epi8(15);
            while i + 16 <= text.len() {
                let v = _mm_loadu_si128(text.as_ptr().add(i).cast());
                let l = _mm_shuffle_epi8(low, _mm_and_si128(v, half));
                let h = _mm_shuffle_epi8(high, _mm_and_si128(_mm_srli_epi16::<4>(v), half));
                let none = _mm_cmpeq_epi8(_mm_and_si128(l, h), _mm_setzero_si128());
                let miss = _mm_movemask_epi8(none) as u32;
                let hit = if NOT { miss } else { !miss & 0xffff };
                if hit != 0 {
                    return i + hit.trailing_zeros() as usize;
                }
                i += 16;
            }
        }
        i + scalar::<NOT>(&text[i..], set)
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::{ByteSet, scalar};
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub unsafe fn neon<const NOT: bool>(text: &[u8], set: &ByteSet) -> usize {
        let mut i = 0;
        // SAFETY: the loop stays within the text.
        unsafe {
            let low = vld1q_u8(set.low.as_ptr());
            let high = vld1q_u8(set.high.as_ptr());
            while i + 16 <= text.len() {
                let v = vld1q_u8(text.as_ptr().add(i));
                let l = vqtbl1q_u8(low, vandq_u8(v, vdupq_n_u8(15)));
                let h = vqtbl1q_u8(high, vshrq_n_u8::<4>(v));
                let hit = vtstq_u8(l, h);
                let hit = if NOT { vmvnq_u8(hit) } else { hit };
                // Four bits for each character.
                let bits = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(hit))));
                if bits != 0 {
                    return i + bits.trailing_zeros() as usize / 4;
                }
                i += 16;
            }
        }
        i + scalar::<NOT>(&text[i..], set)
    }
}

/// Single-byte cascading SIMD kernels: `(find_byte, count_byte)`.
type ByteKernel = fn(&[u8], u8) -> usize;

fn byte_kernels() -> &'static (ByteKernel, ByteKernel) {
    static CHOSEN: OnceLock<(ByteKernel, ByteKernel)> = OnceLock::new();
    CHOSEN.get_or_init(|| byte_tiers()[0].1)
}

pub(crate) fn byte_tiers() -> Vec<(&'static str, (ByteKernel, ByteKernel))> {
    #[allow(unused_mut)]
    let mut all: Vec<(&'static str, (ByteKernel, ByteKernel))> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        let sse42 = is_x86_feature_detected!("sse4.2");
        let avx2 = sse42 && is_x86_feature_detected!("avx2");
        if avx2 && is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw") {
            all.push((
                "avx512",
                (|t, b| unsafe { x86_byte::find_avx512(t, b) }, |t, b| unsafe { x86_byte::count_avx512(t, b) }),
            ));
        }
        if avx2 {
            all.push((
                "avx2",
                (|t, b| unsafe { x86_byte::find_avx2(t, b) }, |t, b| unsafe { x86_byte::count_avx2(t, b) }),
            ));
        }
        if sse42 {
            all.push((
                "sse4.2",
                (|t, b| unsafe { x86_byte::find_sse42(t, b) }, |t, b| unsafe { x86_byte::count_sse42(t, b) }),
            ));
        }
    }
    #[cfg(target_arch = "aarch64")]
    all.push((
        "neon",
        (|t, b| unsafe { arm_byte::find_neon(t, b) }, |t, b| unsafe { arm_byte::count_neon(t, b) }),
    ));
    all.push(("scalar", (find_byte_scalar, count_byte_scalar)));
    all
}

#[inline]
fn find_byte_scalar(text: &[u8], needle: u8) -> usize {
    text.iter().position(|&b| b == needle).unwrap_or(text.len())
}

#[inline]
fn count_byte_scalar(text: &[u8], needle: u8) -> usize {
    text.iter().filter(|&&b| b == needle).count()
}

/// Finds the first occurrence of `needle` in `text`, or `text.len()` (cascading AVX-512 -> AVX2 -> SSE4.2 -> NEON -> scalar).
#[inline]
pub fn find_byte(text: &[u8], needle: u8) -> usize {
    if text.len() < 16 {
        return find_byte_scalar(text, needle);
    }
    (byte_kernels().0)(text, needle)
}

/// Counts occurrences of `needle` in `text` (cascading AVX-512 -> AVX2 -> SSE4.2 -> NEON -> scalar).
#[inline]
pub fn count_byte(text: &[u8], needle: u8) -> usize {
    if text.len() < 16 {
        return count_byte_scalar(text, needle);
    }
    (byte_kernels().1)(text, needle)
}

#[cfg(target_arch = "x86_64")]
mod x86_byte {
    use super::{count_byte_scalar, find_byte_scalar};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx512f,avx512bw")]
    pub unsafe fn find_avx512(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        unsafe {
            let v_n = _mm512_set1_epi8(needle as i8);
            while i + 64 <= text.len() {
                let v = _mm512_loadu_si512(text.as_ptr().add(i).cast());
                let mask = _mm512_cmpeq_epi8_mask(v, v_n);
                if mask != 0 {
                    return i + mask.trailing_zeros() as usize;
                }
                i += 64;
            }
            i + find_avx2(&text[i..], needle)
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn find_avx2(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        unsafe {
            let v_n = _mm256_set1_epi8(needle as i8);
            while i + 32 <= text.len() {
                let v = _mm256_loadu_si256(text.as_ptr().add(i).cast());
                let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_n)) as u32;
                if mask != 0 {
                    return i + mask.trailing_zeros() as usize;
                }
                i += 32;
            }
            i + find_sse42(&text[i..], needle)
        }
    }

    #[target_feature(enable = "sse4.2")]
    pub unsafe fn find_sse42(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        unsafe {
            let v_n = _mm_set1_epi8(needle as i8);
            while i + 16 <= text.len() {
                let v = _mm_loadu_si128(text.as_ptr().add(i).cast());
                let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(v, v_n)) as u32;
                if mask != 0 {
                    return i + mask.trailing_zeros() as usize;
                }
                i += 16;
            }
        }
        i + find_byte_scalar(&text[i..], needle)
    }

    #[target_feature(enable = "avx512f,avx512bw")]
    pub unsafe fn count_avx512(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        let mut total = 0usize;
        unsafe {
            let v_n = _mm512_set1_epi8(needle as i8);
            while i + 64 <= text.len() {
                let v = _mm512_loadu_si512(text.as_ptr().add(i).cast());
                total += _mm512_cmpeq_epi8_mask(v, v_n).count_ones() as usize;
                i += 64;
            }
            total + count_avx2(&text[i..], needle)
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn count_avx2(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        let mut total = 0usize;
        unsafe {
            let v_n = _mm256_set1_epi8(needle as i8);
            while i + 32 <= text.len() {
                let v = _mm256_loadu_si256(text.as_ptr().add(i).cast());
                let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_n)) as u32;
                total += mask.count_ones() as usize;
                i += 32;
            }
            total + count_sse42(&text[i..], needle)
        }
    }

    #[target_feature(enable = "sse4.2")]
    pub unsafe fn count_sse42(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        let mut total = 0usize;
        unsafe {
            let v_n = _mm_set1_epi8(needle as i8);
            while i + 16 <= text.len() {
                let v = _mm_loadu_si128(text.as_ptr().add(i).cast());
                let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(v, v_n)) as u32;
                total += mask.count_ones() as usize;
                i += 16;
            }
        }
        total + count_byte_scalar(&text[i..], needle)
    }
}

#[cfg(target_arch = "aarch64")]
mod arm_byte {
    use super::{count_byte_scalar, find_byte_scalar};
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub unsafe fn find_neon(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        unsafe {
            let v_n = vdupq_n_u8(needle);
            while i + 16 <= text.len() {
                let v = vld1q_u8(text.as_ptr().add(i));
                let hit = vceqq_u8(v, v_n);
                let bits = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(hit))));
                if bits != 0 {
                    return i + bits.trailing_zeros() as usize / 4;
                }
                i += 16;
            }
        }
        i + find_byte_scalar(&text[i..], needle)
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn count_neon(text: &[u8], needle: u8) -> usize {
        let mut i = 0;
        let mut total = 0usize;
        unsafe {
            let v_n = vdupq_n_u8(needle);
            let one = vdupq_n_u8(1);
            while i + 16 <= text.len() {
                let v = vld1q_u8(text.as_ptr().add(i));
                let hit = vandq_u8(vceqq_u8(v, v_n), one);
                total += vaddlvq_u8(hit) as usize;
                i += 16;
            }
        }
        total + count_byte_scalar(&text[i..], needle)
    }
}

// ---------------------------------------------------------------------------
// Cascading Hardware SIMD Prefix-Match Length (AVX-512BW -> AVX2 -> SSE4.2 -> NEON -> SWAR)
// ---------------------------------------------------------------------------

type MatchLenKernel = fn(&[u8], &[u8]) -> usize;

/// Returns the name of the highest active SIMD ISA tier on this CPU.
pub fn active_isa_tier() -> &'static str {
    byte_tiers()[0].0
}

#[inline(always)]
fn match_len_swar(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let va = u64::from_ne_bytes(a[i..i + 8].try_into().unwrap());
        let vb = u64::from_ne_bytes(b[i..i + 8].try_into().unwrap());
        let diff = va ^ vb;
        if diff != 0 {
            #[cfg(target_endian = "little")]
            {
                return i + (diff.trailing_zeros() >> 3) as usize;
            }
            #[cfg(target_endian = "big")]
            {
                return i + (diff.leading_zeros() >> 3) as usize;
            }
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

#[cfg(target_arch = "x86_64")]
mod x86_match {
    use super::match_len_swar;
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx512f", enable = "avx512bw")]
    pub unsafe fn match_avx512(a: &[u8], b: &[u8]) -> usize {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        unsafe {
            while i + 64 <= n {
                let va = _mm512_loadu_si512(a.as_ptr().add(i).cast());
                let vb = _mm512_loadu_si512(b.as_ptr().add(i).cast());
                let neq = _mm512_cmpneq_epi8_mask(va, vb);
                if neq != 0 {
                    return i + neq.trailing_zeros() as usize;
                }
                i += 64;
            }
            i + match_avx2(&a[i..n], &b[i..n])
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn match_avx2(a: &[u8], b: &[u8]) -> usize {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        unsafe {
            while i + 32 <= n {
                let va = _mm256_loadu_si256(a.as_ptr().add(i).cast());
                let vb = _mm256_loadu_si256(b.as_ptr().add(i).cast());
                let eq = _mm256_movemask_epi8(_mm256_cmpeq_epi8(va, vb)) as u32;
                let neq = !eq;
                if neq != 0 {
                    return i + neq.trailing_zeros() as usize;
                }
                i += 32;
            }
            i + match_sse42(&a[i..n], &b[i..n])
        }
    }

    #[target_feature(enable = "sse4.2")]
    pub unsafe fn match_sse42(a: &[u8], b: &[u8]) -> usize {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        unsafe {
            while i + 16 <= n {
                let va = _mm_loadu_si128(a.as_ptr().add(i).cast());
                let vb = _mm_loadu_si128(b.as_ptr().add(i).cast());
                let eq = _mm_movemask_epi8(_mm_cmpeq_epi8(va, vb)) as u32;
                let neq = (!eq) & 0xFFFF;
                if neq != 0 {
                    return i + neq.trailing_zeros() as usize;
                }
                i += 16;
            }
        }
        i + match_len_swar(&a[i..n], &b[i..n])
    }
}

#[cfg(target_arch = "aarch64")]
mod arm_match {
    use super::match_len_swar;
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub unsafe fn match_neon(a: &[u8], b: &[u8]) -> usize {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        unsafe {
            while i + 16 <= n {
                let va = vld1q_u8(a.as_ptr().add(i));
                let vb = vld1q_u8(b.as_ptr().add(i));
                let neq = vmvnq_u8(vceqq_u8(va, vb));
                let bits = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(neq))));
                if bits != 0 {
                    return i + bits.trailing_zeros() as usize / 4;
                }
                i += 16;
            }
        }
        i + match_len_swar(&a[i..n], &b[i..n])
    }
}

pub(crate) fn match_len_tiers() -> Vec<(&'static str, MatchLenKernel)> {
    #[allow(unused_mut)]
    let mut all: Vec<(&'static str, MatchLenKernel)> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        let sse42 = is_x86_feature_detected!("sse4.2");
        let avx2 = sse42 && is_x86_feature_detected!("avx2");
        if avx2 && is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw") {
            all.push(("avx512", |a, b| unsafe { x86_match::match_avx512(a, b) }));
        }
        if avx2 {
            all.push(("avx2", |a, b| unsafe { x86_match::match_avx2(a, b) }));
        }
        if sse42 {
            all.push(("sse4.2", |a, b| unsafe { x86_match::match_sse42(a, b) }));
        }
    }
    #[cfg(target_arch = "aarch64")]
    all.push(("neon", |a, b| unsafe { arm_match::match_neon(a, b) }));
    all.push(("swar", match_len_swar));
    all
}

fn match_len_kernel() -> MatchLenKernel {
    static CHOSEN: OnceLock<MatchLenKernel> = OnceLock::new();
    *CHOSEN.get_or_init(|| match_len_tiers()[0].1)
}

/// Returns the length of the common prefix of `a` and `b` using cascading hardware SIMD
/// (AVX-512BW 64 B/iter -> AVX2 32 B/iter -> SSE4.2/NEON 16 B/iter -> 64-bit SWAR).
#[inline]
pub fn match_len_simd(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    if n < 16 {
        return match_len_swar(a, b);
    }
    (match_len_kernel())(a, b)
}

/// Zero-allocation case-insensitive ASCII substring search accelerated by cascading SIMD
/// `find_byte` jumping directly to first-byte hits. `needle_lower` must be ASCII-lowercased.
#[inline]
pub fn find_icase_simd(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Some(0);
    }
    if nlen > haystack.len() {
        return None;
    }
    let lo = needle_lower[0];
    let hi = lo.to_ascii_uppercase();
    let mut pos = 0usize;
    let limit = haystack.len() - nlen;
    if lo == hi {
        while pos <= limit {
            let rel = find_byte(&haystack[pos..=limit], lo);
            let idx = pos + rel;
            if idx > limit {
                return None;
            }
            if haystack[idx..idx + nlen].eq_ignore_ascii_case(needle_lower) {
                return Some(idx);
            }
            pos = idx + 1;
        }
    } else {
        while pos <= limit {
            let slice = &haystack[pos..=limit];
            let r_lo = find_byte(slice, lo);
            let r_hi = find_byte(&slice[..r_lo], hi);
            let rel = r_lo.min(r_hi);
            let idx = pos + rel;
            if idx > limit {
                return None;
            }
            if haystack[idx..idx + nlen].eq_ignore_ascii_case(needle_lower) {
                return Some(idx);
            }
            pos = idx + 1;
        }
    }
    None
}

/// Appends `s` to `out`, with what `with` returns in place of each character of the set.
pub fn replace_into(out: &mut String, s: &str, set: &ByteSet, with: impl Fn(u8) -> &'static str) {
    let mut rest = s;
    loop {
        let n = set.find(rest.as_bytes());
        // The set only has ASCII characters, so these are never within another.
        out.push_str(&rest[..n]);
        let Some(b) = rest.as_bytes().get(n) else { return };
        out.push_str(with(*b));
        rest = &rest[n + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All tiers against the plain loop: every length and position around the widths of the vectors, and all bytes.
    #[test]
    fn tiers_agree() {
        let sets = [ByteSet::new(b"$\n"), ByteSet::new(b" \t\n\"'\\"), ByteSet::new(b"\0\x7fAz09_")];
        let names: Vec<_> = tiers().into_iter().map(|t| t.0).collect();
        println!("tiers here: {names:?}");
        let mut seed = 1u32;
        for set in &sets {
            for b in 0..=255u8 {
                let expect = set.low[(b & 15) as usize] & set.high[(b >> 4) as usize] != 0;
                assert_eq!(expect, set.has(b));
                assert!(b < 128 || !expect);
            }
            for len in 0..200 {
                for round in 0..12 {
                    let text: Vec<u8> = (0..len)
                        .map(|_| {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            // Mostly characters outside of the set, or all kinds.
                            if round < 8 && !seed.is_multiple_of(61) { b'x' + (seed >> 24) as u8 % 2 } else { (seed >> 16) as u8 }
                        })
                        .collect();
                    let first = text.iter().position(|b| set.has(*b)).unwrap_or(len);
                    let other = text.iter().position(|b| !set.has(*b)).unwrap_or(len);
                    let same = vec![b'$'; len];
                    for (name, (find, skip)) in tiers() {
                        assert_eq!(find(&text, set), first, "{name} {text:?}");
                        assert_eq!(skip(&text, set), other, "{name} {text:?}");
                        assert_eq!(skip(&same, &sets[0]), len, "{name}");
                    }
                    assert_eq!((set.find(&text), set.skip(&text)), (first, other));
                    let fb = text.iter().position(|&b| b == b'\n').unwrap_or(len);
                    let cb = text.iter().filter(|&&b| b == b'\n').count();
                    for (name, (find_b, count_b)) in byte_tiers() {
                        assert_eq!(find_b(&text, b'\n'), fb, "find_byte {name}");
                        assert_eq!(count_b(&text, b'\n'), cb, "count_byte {name}");
                    }
                    assert_eq!((find_byte(&text, b'\n'), count_byte(&text, b'\n')), (fb, cb));
                }
            }
        }
    }

    #[test]
    fn replacing() {
        let mut out = String::new();
        replace_into(&mut out, "a$bä\n$", &ByteSet::new(b"$\n"), |b| if b == b'$' { "$$" } else { "$^" });
        assert_eq!(out, "a$$bä$^$$");
    }

    /// `cargo test --release simd -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement"]
    fn speed() {
        let set = ByteSet::new(b"$\n");
        for len in [16, 60, 200, 4000] {
            let text = vec![b'x'; len];
            print!("{len:5} bytes:");
            for (name, (find, _)) in tiers() {
                let start = std::time::Instant::now();
                let rounds = 40_000_000 / len;
                for _ in 0..rounds {
                    std::hint::black_box(find(std::hint::black_box(&text), &set));
                }
                print!("  {name} {:.1} GB/s", (rounds * len) as f64 / start.elapsed().as_nanos() as f64);
            }
            println!();
        }
    }
}
