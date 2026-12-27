//! Zero-dependency Beyond-SOTA 8-Bucket Evolutionary, Differential & Metamorphic Fuzzing Suite.
//!
//! Run fast smoke pass (included in `cargo test --release --bins`):
//!   `cargo test --release --bins fuzz_smoke_all_buckets`
//!
//! Run full milestone fuzzing campaign:
//!   `cargo test --release --bins beyond_sota_fuzz_suite -- --ignored --nocapture`

use std::collections::HashSet;
use std::time::Instant;

use crate::cas::{
    CompressionProfile, FASTCDC_MAX, FASTCDC_MIN, bcj_x86_decode, bcj_x86_encode, decode_kcas, decompress_deep,
    decompress_lz, encode_kcas_profile, fastcdc_chunk, khash64, rans8_decode, rans8_encode, shuffle4_decode,
    shuffle4_delta_decode, shuffle4_delta_encode, shuffle4_encode,
};
use crate::cpp_index::{
    CppWorkspaceIndex, TrigramIndex, analyze_include_architecture_edges, diff_cpp_api_surface, index_cpp_text,
};
use crate::cpp_modules::{analyze_target_modules, scan_cpp_module};
use crate::exec::{abi_interface_hash, parse_gcc_depfile};
use crate::fmt::{format_cpp_with, format_source};
use crate::json::{self, Value};
use crate::lithify::semantic_token_hash;
use crate::parse;
use crate::refactor::{audit_hotpath, extract_variable, inline_variable};
use crate::simd::{ByteSet, byte_tiers, count_byte, find_byte, find_icase_simd, match_len_simd, match_len_tiers, tiers};

// ---------------------------------------------------------------------------
// Deterministic XorShift64* PRNG + Grey-Box Evolutionary Corpus
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    #[inline]
    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 { 0 } else { (self.next_u64() as usize) % bound }
    }

    #[inline]
    fn u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.u8());
        }
        out
    }
}

struct Corpus {
    seeds: Vec<Vec<u8>>,
    paths: HashSet<u64>,
    max_seeds: usize,
}

impl Corpus {
    fn new(initial: Vec<Vec<u8>>, max_seeds: usize) -> Self {
        Self { seeds: initial, paths: HashSet::new(), max_seeds }
    }

    fn pick<'a>(&'a self, rng: &mut Rng) -> &'a [u8] {
        &self.seeds[rng.usize(self.seeds.len())]
    }

    /// Grey-box behavioral feedback: promotes inputs that hit a new `(discriminant, tag, bucket)` path.
    fn record_path(&mut self, candidate: &[u8], signature: u64) {
        if self.paths.insert(signature) && self.seeds.len() < self.max_seeds && candidate.len() <= 8192 {
            self.seeds.push(candidate.to_vec());
        }
    }
}

fn havoc_mutate(rng: &mut Rng, corpus: &Corpus, dict: &[&[u8]], max_len: usize) -> Vec<u8> {
    let mut buf = corpus.pick(rng).to_vec();
    let ops = 1 + rng.usize(5);
    const INTERESTING_U8: [u8; 9] = [0, 1, 15, 16, 127, 128, 254, 255, b'\n'];
    const INTERESTING_U32: [u32; 8] = [0, 1, 16, 255, 256, 65535, 0x7FFF_FFFF, u32::MAX];

    for _ in 0..ops {
        match rng.usize(10) {
            0 if !buf.is_empty() => {
                let i = rng.usize(buf.len());
                buf[i] ^= 1u8 << rng.usize(8);
            }
            1 if !buf.is_empty() => {
                let i = rng.usize(buf.len());
                buf[i] = INTERESTING_U8[rng.usize(INTERESTING_U8.len())];
            }
            2 if buf.len() >= 4 => {
                let i = rng.usize(buf.len() - 3);
                let v = INTERESTING_U32[rng.usize(INTERESTING_U32.len())].to_le_bytes();
                buf[i..i + 4].copy_from_slice(&v);
            }
            3 if !buf.is_empty() => {
                let i = rng.usize(buf.len());
                let d = (1 + rng.usize(35)) as u8;
                buf[i] = if rng.usize(2) == 0 { buf[i].wrapping_add(d) } else { buf[i].wrapping_sub(d) };
            }
            4 if buf.len() > 2 => {
                let a = rng.usize(buf.len());
                let del = (1 + rng.usize(16)).min(buf.len() - a);
                buf.drain(a..a + del);
            }
            5 if !buf.is_empty() && buf.len() < max_len => {
                let a = rng.usize(buf.len());
                let len = (1 + rng.usize(16)).min(buf.len() - a).min(max_len - buf.len());
                let chunk = buf[a..a + len].to_vec();
                let dst = rng.usize(buf.len() + 1);
                buf.splice(dst..dst, chunk);
            }
            6 if corpus.seeds.len() > 1 && buf.len() < max_len => {
                let other = corpus.pick(rng);
                if !other.is_empty() {
                    let cut = rng.usize(buf.len() + 1);
                    let take = other.len().min(max_len.saturating_sub(cut));
                    let start = rng.usize(other.len());
                    let end = (start + take).min(other.len());
                    buf.truncate(cut);
                    buf.extend_from_slice(&other[start..end]);
                }
            }
            7 if !dict.is_empty() && buf.len() < max_len => {
                let tok = dict[rng.usize(dict.len())];
                if buf.len() + tok.len() <= max_len {
                    let pos = rng.usize(buf.len() + 1);
                    buf.splice(pos..pos, tok.iter().copied());
                }
            }
            8 if !buf.is_empty() => {
                let new_len = rng.usize(buf.len());
                buf.truncate(new_len);
            }
            _ => {
                if buf.len() < max_len {
                    let pos = rng.usize(buf.len() + 1);
                    buf.insert(pos, rng.u8());
                }
            }
        }
    }
    buf
}

fn path_sig(tag: u64, res_ok: bool, err: Option<&str>, out_len: usize) -> u64 {
    let mut h = tag ^ if res_ok { 0xA5A5_5A5A } else { 0x5A5A_A5A5 };
    if let Some(e) = err {
        h ^= khash64(e.as_bytes());
    }
    h ^ ((out_len.next_power_of_two() as u64).rotate_left(17))
}

// ---------------------------------------------------------------------------
// Bucket 1: KCAS v3 / KAON-LZ / KAON-DEEP / rANS8 / BCJ / Shuffle4
// ---------------------------------------------------------------------------

fn fuzz_bucket_cas(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            encode_kcas_profile(b"hello kaon world hello kaon world hello kaon world hello kaon world", CompressionProfile::Fast),
            encode_kcas_profile(&vec![0xE8u8; 4096], CompressionProfile::Deep),
            encode_kcas_profile(b"KCAS raw test payload", CompressionProfile::Off),
        ],
        256,
    );
    let dict: &[&[u8]] = &[b"KCAS", &[0xFF, 0xFF, 0xFF, 0xFF], &[0, 0, 0, 0], &[1, 0, 0, 0]];

    // Multi-block stress (> 256 KiB LZ and > 512 KiB DEEP)
    let mut big = Vec::with_capacity(600 * 1024);
    for i in 0..(600 * 1024) {
        big.push(((i * 31) ^ (i >> 7)) as u8);
    }
    for prof in [CompressionProfile::Off, CompressionProfile::Fast, CompressionProfile::Deep, CompressionProfile::Auto] {
        let enc = encode_kcas_profile(&big, prof);
        let dec = decode_kcas(&enc).expect("multi-block KCAS roundtrip");
        assert_eq!(dec, big, "multi-block mismatch for {prof:?}");
    }

    for i in 0..iters {
        // 1a. Differential roundtrip across all codecs & filters
        let len = match i % 5 {
            0 => rng.usize(96),
            1 => 64 + rng.usize(2048),
            2 => 256 + rng.usize(1024),
            _ => rng.usize(512),
        };
        let mut raw = vec![0u8; len];
        match i % 4 {
            0 => {
                // High-repetition / RLE-like
                let sym = rng.u8();
                raw.fill(sym);
                if len > 8 {
                    raw[len / 2] ^= 1;
                }
            }
            1 => {
                // x86-like E8/E9 call/jmp stream
                for b in &mut raw {
                    *b = if rng.usize(12) == 0 { 0xE8 } else { rng.u8() };
                }
            }
            2 => {
                // Structured 4-byte records (DWARF / float arrays)
                for chunk in raw.chunks_exact_mut(4) {
                    let v = (rng.usize(64) as u32).to_le_bytes();
                    chunk.copy_from_slice(&v);
                }
            }
            _ => raw = rng.bytes(len),
        }

        let prof = match i % 4 {
            0 => CompressionProfile::Off,
            1 => CompressionProfile::Fast,
            2 => CompressionProfile::Deep,
            _ => CompressionProfile::Auto,
        };
        let kcas = encode_kcas_profile(&raw, prof);
        let dec = decode_kcas(&kcas).expect("KCAS roundtrip must succeed");
        assert_eq!(dec, raw, "KCAS roundtrip mismatch");

        // Silent-corruption oracle: flipping any bit in KCAS must either fail or decode bit-identically (e.g. unused bitstream padding bit)
        if !kcas.is_empty() {
            let mut corrupt = kcas.clone();
            let pos = rng.usize(corrupt.len());
            corrupt[pos] ^= 1u8 << rng.usize(8);
            if let Ok(decoded) = decode_kcas(&corrupt) {
                assert_eq!(decoded, raw, "silent data corruption on bit flip at {pos}");
            }
        }

        // Direct filter & rANS roundtrips
        if len >= 16 {
            let mut bcj = raw.clone();
            bcj_x86_encode(&mut bcj);
            bcj_x86_decode(&mut bcj);
            assert_eq!(bcj, raw, "BCJ roundtrip");

            let s4 = shuffle4_encode(&raw);
            assert_eq!(shuffle4_decode(&s4), raw, "shuffle4 roundtrip");

            let s4d = shuffle4_delta_encode(&raw);
            assert_eq!(shuffle4_delta_decode(&s4d), raw, "shuffle4_delta roundtrip");

            if let Some(r) = rans8_encode(&raw) {
                let rd = rans8_decode(&r, raw.len()).expect("rans8 roundtrip");
                assert_eq!(rd, raw, "rans8 roundtrip");
            }
        }

        // FastCDC chunk coverage & boundary invariants
        let chunks = fastcdc_chunk(&raw);
        let mut cursor = 0usize;
        for (ci, c) in chunks.iter().enumerate() {
            assert_eq!(c.offset, cursor, "FastCDC gap/overlap");
            assert!(c.len > 0 && c.len <= FASTCDC_MAX, "FastCDC chunk size out of bounds");
            if ci + 1 < chunks.len() {
                assert!(c.len >= FASTCDC_MIN, "FastCDC non-final chunk below min");
            }
            cursor += c.len;
        }
        assert_eq!(cursor, raw.len(), "FastCDC must cover entire input");

        // 1b. Adversarial havoc corruption against all decoders (zero panics / zero OOMs)
        let mutated = havoc_mutate(rng, &corpus, dict, 4096);
        let r_kcas = decode_kcas(&mutated);
        corpus.record_path(&mutated, path_sig(1, r_kcas.is_ok(), r_kcas.as_ref().err().map(|s| s.as_str()), r_kcas.as_ref().map_or(0, |v| v.len())));

        let exp = rng.usize(4096);
        let r_lz = decompress_lz(&mutated, exp);
        corpus.record_path(&mutated, path_sig(2, r_lz.is_ok(), r_lz.as_ref().err().map(|s| s.as_str()), r_lz.as_ref().map_or(0, |v| v.len())));

        let r_deep = decompress_deep(&mutated, exp);
        corpus.record_path(&mutated, path_sig(3, r_deep.is_ok(), r_deep.as_ref().err().map(|s| s.as_str()), r_deep.as_ref().map_or(0, |v| v.len())));

        let r_rans = rans8_decode(&mutated, exp);
        corpus.record_path(&mutated, path_sig(4, r_rans.is_ok(), r_rans.as_ref().err().map(|s| s.as_str()), r_rans.as_ref().map_or(0, |v| v.len())));
    }
    (iters, corpus.paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 2: Cascading Hardware SIMD Differential Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_simd(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let set_tiers = tiers();
    let b_tiers = byte_tiers();
    let m_tiers = match_len_tiers();
    let mut paths = HashSet::new();

    for i in 0..iters {
        let len = match i % 6 {
            0 => rng.usize(70),
            1 => 64 + rng.usize(16),
            2 => 128 + rng.usize(64),
            3 => 256 + rng.usize(512),
            4 => rng.usize(17),
            _ => rng.usize(2048),
        };
        let text = rng.bytes(len);
        let needle = rng.u8();

        // Single-byte differential across all hardware tiers
        let ref_find = text.iter().position(|&b| b == needle).unwrap_or(len);
        let ref_count = text.iter().filter(|&&b| b == needle).count();
        for &(name, (fb, cb)) in &b_tiers {
            assert_eq!(fb(&text, needle), ref_find, "find_byte tier {name} mismatch (len={len})");
            assert_eq!(cb(&text, needle), ref_count, "count_byte tier {name} mismatch (len={len})");
        }
        assert_eq!(find_byte(&text, needle), ref_find);
        assert_eq!(count_byte(&text, needle), ref_count);

        // Random ASCII ByteSet differential across all hardware tiers
        let set_len = 1 + rng.usize(16);
        let chars: Vec<u8> = (0..set_len).map(|_| rng.u8() & 0x7F).collect();
        let set = ByteSet::new(&chars);
        let ref_sfind = text.iter().position(|&b| set.has(b)).unwrap_or(len);
        let ref_sskip = text.iter().position(|&b| !set.has(b)).unwrap_or(len);
        for &(name, (sf, ss)) in &set_tiers {
            assert_eq!(sf(&text, &set), ref_sfind, "ByteSet::find tier {name} mismatch");
            assert_eq!(ss(&text, &set), ref_sskip, "ByteSet::skip tier {name} mismatch");
        }
        assert_eq!(set.find(&text), ref_sfind);
        assert_eq!(set.skip(&text), ref_sskip);

        // Prefix-match SIMD differential across all hardware tiers (AVX-512 / AVX2 / SSE4.2 / NEON / SWAR)
        let mut b_buf = text.clone();
        if !b_buf.is_empty() && rng.usize(4) != 0 {
            let diff_pos = rng.usize(b_buf.len());
            b_buf[diff_pos] ^= 1 + (rng.u8() & 0x7F);
        }
        let ref_mlen = text.iter().zip(b_buf.iter()).take_while(|(x, y)| x == y).count();
        for &(name, mf) in &m_tiers {
            assert_eq!(mf(&text, &b_buf), ref_mlen, "match_len tier {name} mismatch (len={len})");
        }
        assert_eq!(match_len_simd(&text, &b_buf), ref_mlen);

        // Zero-allocation SIMD case-insensitive substring search differential
        let ascii_hay: String = text.iter().take(192).map(|&b| (b'A' + (b % 58)) as char).collect();
        let nlen = 1 + rng.usize(8);
        let ascii_ndl: String = (0..nlen).map(|_| (b'a' + (rng.u8() % 26)) as char).collect();
        let ref_icase = ascii_hay.to_ascii_lowercase().find(&ascii_ndl);
        assert_eq!(find_icase_simd(ascii_hay.as_bytes(), ascii_ndl.as_bytes()), ref_icase, "find_icase_simd mismatch");

        paths.insert(((ref_find == len) as u64) | ((ref_count.min(7) as u64) << 1) | ((len % 64) as u64) << 4);
    }
    (iters, paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 3: RFC 8259 JSON Structure-Aware Roundtrip & Havoc Fuzzer
// ---------------------------------------------------------------------------

fn gen_json_value(rng: &mut Rng, depth: usize) -> Value {
    if depth == 0 {
        return match rng.usize(4) {
            0 => Value::Null,
            1 => Value::Bool(rng.usize(2) == 0),
            2 => {
                let n = (rng.next_u64() as i64) / 2;
                if n >= 0 { Value::from(n as u64) } else { Value::from(n) }
            }
            _ => {
                let mut s = String::new();
                for _ in 0..rng.usize(24) {
                    let ch = match rng.usize(10) {
                        0 => '"',
                        1 => '\\',
                        2 => '\n',
                        3 => '\t',
                        4 => '\r',
                        5 => 'ñ',
                        6 => '🚀',
                        _ => (b'a' + (rng.usize(26) as u8)) as char,
                    };
                    s.push(ch);
                }
                Value::String(s)
            }
        };
    }
    match rng.usize(5) {
        0..=2 => gen_json_value(rng, 0),
        3 => {
            let n = rng.usize(5);
            Value::Array((0..n).map(|_| gen_json_value(rng, depth - 1)).collect())
        }
        _ => {
            let mut map = json::Map::new();
            for k in 0..rng.usize(5) {
                map.insert(format!("k{k}_{}", rng.usize(10)), gen_json_value(rng, depth - 1));
            }
            Value::Object(map)
        }
    }
}

fn fuzz_bucket_json(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            br#"{"a":[1,2,true,false,null,"hi\n\u0041"]}"#.to_vec(),
            br#"[[[[[]]]]]"#.to_vec(),
            br#"-1.25e+10"#.to_vec(),
        ],
        256,
    );
    let dict: &[&[u8]] = &[b"{", b"}", b"[", b"]", b":", b",", b"\"", b"\\uD800", b"null", b"true", b"1e999"];

    for _ in 0..iters {
        // Structure-aware exact roundtrip
        let v = gen_json_value(rng, 3);
        let s = json::to_string(&v).expect("to_string");
        let parsed = json::parse_value(s.as_bytes()).expect("parse_value roundtrip");
        assert_eq!(parsed, v, "JSON roundtrip mismatch for {s}");

        // Havoc malformed bytes
        let mutated = havoc_mutate(rng, &corpus, dict, 2048);
        let res = json::parse_value(&mutated);
        corpus.record_path(&mutated, path_sig(10, res.is_ok(), res.as_ref().err().map(|e| e.as_str()), mutated.len()));
    }
    (iters, corpus.paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 4: C++23 Formatter Metamorphic & Idempotency Fuzzer
// ---------------------------------------------------------------------------

fn gen_cpp_program(rng: &mut Rng) -> String {
    let mut s = String::new();
    let headers = ["<vector>", "<string>", "<cstdint>", "<algorithm>", "\"player.hpp\"", "\"math.hpp\""];
    for _ in 0..rng.usize(4) {
        s.push_str(&format!("#include {}\n", headers[rng.usize(headers.len())]));
    }
    if rng.usize(3) == 0 {
        s.push_str("#if defined(DEBUG)\nconstexpr int kMode = 1;\n#else\nconstexpr int kMode = 2;\n#endif\n");
    }
    s.push_str("namespace engine {\n");
    if rng.usize(2) == 0 {
        s.push_str("enum class Kind { Alpha = 1, BetaLongName = 2, Gamma = 3 };\n");
    }
    s.push_str("template <typename T>\nclass Widget {\npublic:\n");
    let n_methods = 1 + rng.usize(3);
    for m in 0..n_methods {
        let ret = if m % 2 == 0 { "int" } else { "void" };
        let body = if ret == "int" {
            match rng.usize(3) {
                0 => "auto s = R\"tag(hello { [ ] } // not comment)tag\"; return (int)x + 1;",
                1 => "auto fn = [&](int v) { return v * 2; }; return fn(x);",
                _ => "if (x > 0) { return x + 1; } else { return -x; }",
            }
        } else {
            "x += 1;"
        };
        s.push_str(&format!("  {ret} step_{m}(int x, float y) {{ {body} }}\n"));
    }
    s.push_str("};\n} // namespace engine\n");
    s
}

fn fuzz_bucket_fmt(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            b"int f(int a, int b) { return a + b; }\n".to_vec(),
            b"#include <vector>\n#include <string>\nclass A { public: int x; };\n".to_vec(),
            b"auto s = R\"(raw\nstring)\";\n".to_vec(),
        ],
        256,
    );
    let dict: &[&[u8]] = &[
        b"class ", b"template<typename T>", b"#include <", b"#if 1\n", b"#endif\n", b"R\"(", b")\"", b"// ", b"/* ", b" */", b"{", b"}", b";",
    ];

    for _ in 0..iters {
        // Structure-aware idempotency oracle (both sort=false and sort=true)
        let prog = gen_cpp_program(rng);
        let f1 = format_cpp_with(&prog, false);
        let f2 = format_cpp_with(&f1, false);
        assert_eq!(f1, f2, "format_cpp_with(sort=false) not idempotent:\n--- f1 ---\n{f1}\n--- f2 ---\n{f2}");

        let s1 = format_cpp_with(&prog, true);
        let s2 = format_cpp_with(&s1, true);
        assert_eq!(s1, s2, "format_cpp_with(sort=true) not idempotent:\n--- s1 ---\n{s1}\n--- s2 ---\n{s2}");

        // Havoc UTF-8 bytes -> zero panics
        let mutated = havoc_mutate(rng, &corpus, dict, 2048);
        let txt = String::from_utf8_lossy(&mutated);
        let out = format_cpp_with(&txt, false);
        corpus.record_path(&mutated, path_sig(20, true, None, out.len()));
    }
    (iters, corpus.paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 5: `kaon.build` Parser & Formatter Fuzzing
// ---------------------------------------------------------------------------

fn gen_kaon_build(rng: &mut Rng) -> String {
    let mut s = String::from("project('demo', 'cpp', default_options: ['cpp_std=c++23'])\n");
    s.push_str("srcs = ['main.cpp', 'core.cpp']\n");
    if rng.usize(2) == 0 {
        s.push_str("if get_option('buildtype') == 'release'\n  srcs += ['fast.cpp']\nelse\n  srcs += ['debug.cpp']\nendif\n");
    }
    s.push_str("executable('demo', srcs, cpp_args: ['-O2', '-Wall'])\n");
    s
}

fn fuzz_bucket_build_parser(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            b"project('a', 'cpp')\nexecutable('a', 'a.cpp')\n".to_vec(),
            b"x = [1, 2, 3]\nforeach i : x\n  message(i)\nendforeach\n".to_vec(),
        ],
        256,
    );
    let dict: &[&[u8]] = &[b"if ", b"endif\n", b"foreach ", b"endforeach\n", b"project(", b"'str'", b"'''", b"[", b"]", b"{", b"}", b"=="];

    for _ in 0..iters {
        let valid = gen_kaon_build(rng);
        assert!(parse::parse(&valid).is_ok(), "valid kaon.build failed to parse");
        let b1 = format_source(&valid).expect("format_source on valid build");
        let b2 = format_source(&b1).expect("format_source second pass");
        assert_eq!(b1, b2, "format_source not idempotent");

        let mutated = havoc_mutate(rng, &corpus, dict, 1536);
        let txt = String::from_utf8_lossy(&mutated);
        let p = parse::parse(&txt);
        let _ = format_source(&txt);
        corpus.record_path(&mutated, path_sig(30, p.is_ok(), p.as_ref().err().map(|e| e.msg.as_str()), mutated.len()));
    }
    (iters, corpus.paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 6: C++23 Indexer, Semantic API Diff & Module Wave Planner Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_index_and_modules(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            b"export module m;\nexport import std;\nexport int add(int a, int b) { return a + b; }\n".to_vec(),
            b"module m:part;\nclass Node : public Object {};\n".to_vec(),
        ],
        256,
    );
    let dict: &[&[u8]] = &[b"export module ", b"import :", b"concept ", b"namespace ", b"class ", b"public:", b"virtual ", b"noexcept"];

    for i in 0..iters {
        // Metamorphic formatting/body-invariance oracle for diff_cpp_api_surface
        let v1 = format!("class Svc{i} {{ public: int run(float dt) {{ return 1; }} }};\n");
        let v1_fmt = format!("// header comment\nclass   Svc{i} {{\npublic:\n  /* doc */\n  int run(float dt) {{ return {}; }}\n}};\n", 10 + (i % 90));
        let v2_break = format!("class Svc{i} {{ public: int run(double dt) {{ return 1; }} }};\n");

        let d_same = diff_cpp_api_surface(&v1, &v1_fmt);
        assert!(!d_same.breaking && d_same.added.is_empty() && d_same.removed.is_empty() && d_same.changed.is_empty(), "metamorphic API diff false positive: {d_same:?}");
        let d_break = diff_cpp_api_surface(&v1, &v2_break);
        assert!(d_break.breaking, "metamorphic API diff missed breaking change: {d_break:?}");

        // TrigramIndex 100% recall invariant + Tarjan SCC include-cycle invariant
        if i % 4 == 0 {
            let mut tri = TrigramIndex::new();
            let needle = format!("sym_{}", i % 17);
            let doc_a = format!("int {needle}(int x) {{ return x + 1; }}");
            let doc_b = format!("void other_{i}() {{}}");
            tri.add_document("a.hpp", &doc_a);
            tri.add_document("b.hpp", &doc_b);
            let cands = tri.candidate_files(&needle.to_ascii_uppercase());
            assert!(cands.contains(&"a.hpp"), "TrigramIndex missed true positive for {needle}");

            let n_nodes = 3 + rng.usize(6);
            let mut edges: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
            for u in 0..n_nodes {
                let mut vs = Vec::new();
                for _ in 0..rng.usize(3) {
                    vs.push(format!("h{}.hpp", rng.usize(n_nodes)));
                }
                edges.insert(format!("h{u}.hpp"), vs);
            }
            let arch = analyze_include_architecture_edges(&edges);
            assert!(arch.total_files <= n_nodes);
        }

        // Havoc fuzzing of indexer + module scanner + wave planner
        let mutated = havoc_mutate(rng, &corpus, dict, 1536);
        let txt = String::from_utf8_lossy(&mutated);
        let idx = index_cpp_text("fuzz.cppm", &txt, &[], ".");
        let scan = scan_cpp_module(&txt);
        let g = analyze_target_modules(&[("a.cppm".into(), txt.to_string()), ("b.cppm".into(), "export module b;\nimport a;\n".into())]);
        if let Ok(graph) = &g {
            let _ = graph.plan_waves("pcm");
        }
        corpus.record_path(
            &mutated,
            path_sig(40, g.is_ok(), g.as_ref().err().map(|e| e.as_str()), idx.symbols.len() + scan.requires.len()),
        );
    }
    (iters, corpus.paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 7: Shuriken Depfile, COFF/ELF64 ABI Hash & Semantic Token Hash Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_exec_and_cache(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            b"out.o: src/a.cpp \\\n  C:\\hdr\\b.hpp inc/c.h\n".to_vec(),
            b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            b"MZ\x90\x00\x03\x00\x00\x00\x04\x00\x00\x00\xFF\xFF\x00\x00".to_vec(),
        ],
        256,
    );
    let dict: &[&[u8]] = &[b"\\\n", b": ", b"\x7fELF", b"MZ", b"PE\0\0", b" ", b"\t"];

    for i in 0..iters {
        // Metamorphic comment/whitespace invariance for Lithify semantic_token_hash
        let a = format!("int f{i}(int x) {{ return x + 1; }}\n");
        let b = format!("// comment {i}\nint   f{i}( int x ) {{\n  /* inner */ return x + 1;\n}}\n");
        assert_eq!(semantic_token_hash(&a), semantic_token_hash(&b), "semantic_token_hash must ignore comments/whitespace");

        let mutated = havoc_mutate(rng, &corpus, dict, 2048);
        let dep_txt = String::from_utf8_lossy(&mutated);
        let deps = parse_gcc_depfile(&dep_txt);
        let abi = abi_interface_hash(&mutated);
        let _ = semantic_token_hash(&dep_txt);
        corpus.record_path(&mutated, path_sig(50, abi.is_some(), None, deps.len()));
    }
    (iters, corpus.paths.len())
}

// ---------------------------------------------------------------------------
// Bucket 8: C++23 Refactoring & Universal Real-Time Hot-Path Auditor Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_refactor_and_hotpath(rng: &mut Rng, iters: usize) -> (usize, usize) {
    let mut corpus = Corpus::new(
        vec![
            b"void step(double dt) noexcept { auto p = new int(1); }\n[[clang::nonblocking]] void mix() { std::lock_guard<std::mutex> g(m); }\n".to_vec(),
            b"int f(int a) {\n  int x = a + 1;\n  return x * 2 + (a + 1);\n}\n".to_vec(),
        ],
        256,
    );
    let dict: &[&[u8]] = &[
        b"noexcept", b"[[gnu::hot]]", b"[[clang::nonblocking]]", b"// kaon:hot\n", b"std::make_unique", b"std::lock_guard", b"throw ", b"auto ", b"return ",
    ];

    let mut ws = CppWorkspaceIndex::new(".");
    for _ in 0..iters {
        let mutated = havoc_mutate(rng, &corpus, dict, 1536);
        let txt = String::from_utf8_lossy(&mutated);
        ws.update_file("fuzz_hotpath.cpp", &txt);
        let audit = audit_hotpath(&ws, "fuzz_hotpath.cpp", &txt);
        let lines: Vec<&str> = txt.lines().collect();
        if !lines.is_empty() {
            let ln = rng.usize(lines.len());
            let col = rng.usize(lines[ln].len().saturating_add(1));
            let _ = extract_variable("fuzz_hotpath.cpp", &txt, ln, col, ln, col.saturating_add(4), "tmp");
            let _ = inline_variable("fuzz_hotpath.cpp", &txt, ln, col);
        }
        corpus.record_path(&mutated, path_sig(60, true, None, audit.len()));
    }
    (iters, corpus.paths.len())
}

fn run_all_buckets(scale: usize, verbose: bool) {
    let mut rng = Rng::new(0x4B41_4F4E_5F46_555A); // "KAON_FUZ"
    let t0 = Instant::now();
    let specs: [(&str, usize, fn(&mut Rng, usize) -> (usize, usize)); 8] = [
        ("B1 KCAS/LZ/DEEP/rANS/Filters", 120 * scale, fuzz_bucket_cas),
        ("B2 Cascading Hardware SIMD", 400 * scale, fuzz_bucket_simd),
        ("B3 RFC 8259 JSON Roundtrip/Havoc", 300 * scale, fuzz_bucket_json),
        ("B4 C++23 Formatter Metamorphic", 120 * scale, fuzz_bucket_fmt),
        ("B5 kaon.build Parser/Formatter", 250 * scale, fuzz_bucket_build_parser),
        ("B6 C++23 Index/API-Diff/Modules", 150 * scale, fuzz_bucket_index_and_modules),
        ("B7 Exec Depfile/ABI/SemHash", 300 * scale, fuzz_bucket_exec_and_cache),
        ("B8 Refactor/Hot-Path Audit", 150 * scale, fuzz_bucket_refactor_and_hotpath),
    ];

    let mut total_iters = 0usize;
    let mut total_paths = 0usize;
    for (name, iters, func) in specs {
        let bt = Instant::now();
        let (done, paths) = func(&mut rng, iters);
        let dt = bt.elapsed().as_secs_f64();
        total_iters += done;
        total_paths += paths;
        if verbose {
            println!("  [PASS] {name:<34} | {done:>6} iters | {paths:>4} paths | {dt:>6.2}s ({:.0} exec/s)", done as f64 / dt.max(1e-6));
        }
    }
    if verbose {
        let total_s = t0.elapsed().as_secs_f64();
        println!(
            "=== KAON 8-BUCKET FUZZ CAMPAIGN COMPLETE: {total_iters} total iterations, {total_paths} distinct behavioral paths, 0 crashes/panics/invariant failures in {total_s:.2}s ==="
        );
    }
}

/// Fast always-on smoke pass across all 8 fuzz buckets (runs in `cargo test --release --bins`).
#[test]
fn fuzz_smoke_all_buckets() {
    run_all_buckets(1, false);
}

/// Deep milestone multi-bucket evolutionary + differential + metamorphic fuzzing campaign.
#[test]
#[ignore = "milestone multi-bucket fuzzing campaign"]
fn beyond_sota_fuzz_suite() {
    run_all_buckets(15, true);
}
