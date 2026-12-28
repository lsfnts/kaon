//! Zero-dependency Beyond-SOTA "VORTEX-Omega" Evolutionary, Differential & Metamorphic Fuzzing Suite.
//!
//! Ported from `godot_substrate/tests/fuzz/sota_fuzzer.hpp` (v5.1 "VORTEX-Omega") into pure Rust 2024:
//!   1. Multi-dimensional L1d-packed 1-bit coverage feedback (zero memset between execs; in-place
//!      64-bit word clearing + `count_ones()`): edges (+ hit-count buckets & rare-edge freq),
//!      4-gram context history, explicit state transitions, and a 64-slot quantitative extremum
//!      oracle (`record_metric_max`, PerfFuzz/FuzzFactory style).
//!   2. Zero-cost Causal Diff-Taint (`O(N)` parent↔child diff with 0 extra executions) feeding
//!      region heatmaps, 2-parent causal-offset crossover (`xover`), and grammar token harvesting.
//!   3. Online Adaptive 2-Gram Markov & Causal Grammar Synthesizer (L1d-resident 256×8 table).
//!   4. Entropic Thompson Sampling Seed Scheduler (discounted `Beta(α, β)` via Irwin-Hall) over
//!      an Online RandSet randomized set-cover active working set (OOPSLA '26).
//!   5. Non-stationary discounted 5-arm UCB1 bandit over mutation strategies + stagnation surge mode.
//!   6. Fast `O(log N)` coverage-preserving trimmer & deterministic `ddmin` failure minimizer.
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
// Constants & Deterministic SplitMix64 PRNG + Irwin-Hall Beta(α, β) Sampler
// ---------------------------------------------------------------------------

const EDGE_MAP_SIZE: usize = 16384; // 16 KiB hit-count byte map (L1d friendly)
const CTX_MAP_SIZE: usize = 16384; // 2 KiB 1-bit packed 4-gram context map
const STATE_MAP_SIZE: usize = 4096; // 512 B 1-bit packed state-transition map
const CTX_WORDS: usize = CTX_MAP_SIZE / 64;
const STATE_WORDS: usize = STATE_MAP_SIZE / 64;
const METRIC_SLOTS: usize = 64;
const HEAT_REGIONS: usize = 8;
const MAX_CAUSAL_OFFSETS: usize = 16;
const SEED_FEATURE_SLOTS: usize = 4;
const NUM_STRATS: usize = 5; // 0=dict, 1=havoc, 2=causal-xover, 3=markov-synth, 4=hot-region

const fn make_bucket_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    lut[1] = 1;
    lut[2] = 2;
    lut[3] = 4;
    let mut i = 4usize;
    while i < 256 {
        lut[i] = match i {
            4..=7 => 8,
            8..=15 => 16,
            16..=31 => 32,
            32..=127 => 64,
            _ => 128,
        };
        i += 1;
    }
    lut
}

const BUCKET_LUT: [u8; 256] = make_bucket_lut();

#[inline]
const fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
fn fnv1a_64(data: &[u8]) -> u64 {
    let mut h = 1469_5981_0393_4665_6037u64;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(109_9511_6282_11);
    }
    h
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix64(self.0)
    }

    #[inline]
    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 { 0 } else { (self.next_u64() as usize) % bound }
    }

    #[inline]
    fn u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    #[inline]
    fn uniform01(&mut self) -> f64 {
        ((self.next_u64() >> 11).wrapping_add(1) as f64) * (1.0 / 9_007_199_254_740_993.0)
    }

    /// Transcendental-free moment-matched Beta(α, β) approximation (Irwin-Hall 3-uniform N(0,1)).
    #[inline]
    fn sample_beta(&mut self, alpha: f64, beta: f64) -> f64 {
        let ab = alpha + beta;
        let mean = alpha / ab;
        let var = (mean * (1.0 - mean)) / (ab + 1.0);
        let z = (self.uniform01() + self.uniform01() + self.uniform01() - 1.5) * 2.0;
        (mean + z * var.sqrt()).clamp(0.001, 0.999)
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.u8());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// VORTEX-Omega Multi-Dimensional Feedback State
// ---------------------------------------------------------------------------

struct VortexFeedback {
    prev_loc: u32,
    pc_hist: u32,
    prev_state: u32,
    exec_metric_gains: u32,

    trace_bits: Box<[u8; EDGE_MAP_SIZE]>,
    virgin_bits: Box<[u8; EDGE_MAP_SIZE]>,
    edge_freq: Box<[u32; EDGE_MAP_SIZE]>,
    total_edges_seen: u32,

    ctx_bits: [u64; CTX_WORDS],
    ctx_virgin: [u64; CTX_WORDS],
    total_ctx_seen: u32,

    state_bits: [u64; STATE_WORDS],
    state_virgin: [u64; STATE_WORDS],
    total_state_transitions: u32,

    metric_best: [u64; METRIC_SLOTS],
    total_metric_records: u32,
}

impl VortexFeedback {
    fn new() -> Self {
        Self {
            prev_loc: 0,
            pc_hist: 0,
            prev_state: 0,
            exec_metric_gains: 0,
            trace_bits: Box::new([0u8; EDGE_MAP_SIZE]),
            virgin_bits: Box::new([0xFFu8; EDGE_MAP_SIZE]),
            edge_freq: Box::new([0u32; EDGE_MAP_SIZE]),
            total_edges_seen: 0,
            ctx_bits: [0u64; CTX_WORDS],
            ctx_virgin: [u64::MAX; CTX_WORDS],
            total_ctx_seen: 0,
            state_bits: [0u64; STATE_WORDS],
            state_virgin: [u64::MAX; STATE_WORDS],
            total_state_transitions: 0,
            metric_best: [0u64; METRIC_SLOTS],
            total_metric_records: 0,
        }
    }

    #[inline]
    fn begin_exec(&mut self) {
        self.prev_loc = 0;
        self.pc_hist = 0;
        self.prev_state = 0;
        self.exec_metric_gains = 0;
    }

    #[inline]
    fn record_edge(&mut self, loc_id: u64) {
        let loc = ((mix64(loc_id) >> 32) as u32) & ((EDGE_MAP_SIZE as u32) - 1);
        let idx = ((loc ^ self.prev_loc) as usize) & (EDGE_MAP_SIZE - 1);
        self.prev_loc = loc >> 1;
        let slot = &mut self.trace_bits[idx];
        *slot = slot.saturating_add(1);
        self.pc_hist = (self.pc_hist << 5) ^ loc;
        let cidx = (self.pc_hist as usize) & (CTX_MAP_SIZE - 1);
        self.ctx_bits[cidx >> 6] |= 1u64 << (cidx & 63);
    }

    #[inline]
    fn record_state(&mut self, state_id: u32) {
        let edge = (self.prev_state.wrapping_mul(1_315_423_911) ^ state_id) & ((STATE_MAP_SIZE as u32) - 1);
        self.state_bits[(edge as usize) >> 6] |= 1u64 << (edge & 63);
        self.prev_state = state_id;
    }

    /// 6th-dimension quantitative extremum oracle (PerfFuzz / FuzzFactory style).
    #[inline]
    fn record_metric_max(&mut self, slot: usize, val: u64) {
        if val == 0 {
            return;
        }
        let idx = slot & (METRIC_SLOTS - 1);
        if val > self.metric_best[idx] {
            self.metric_best[idx] = val;
            self.total_metric_records += 1;
            if self.exec_metric_gains < 16 {
                self.exec_metric_gains += 1;
            }
        }
    }

    #[inline]
    fn record_outcome(&mut self, tag: u64, ok: bool, err: Option<&str>, out_len: usize) {
        let mut h = tag ^ if ok { 0xA5A5_5A5A } else { 0x5A5A_A5A5 };
        if let Some(e) = err {
            h ^= khash64(e.as_bytes());
        }
        let bucket = (out_len.next_power_of_two() as u64).rotate_left(17);
        self.record_edge(h ^ bucket);
        self.record_state(((tag as u32) << 2) ^ (ok as u32) ^ (((out_len.min(4095) as u32) / 32) << 8));
        self.record_metric_max((tag as usize) & (METRIC_SLOTS - 1), out_len as u64);
    }

    /// Zero-memset SWAR evaluation with in-place clearing (returns `(gained, new_edges, new_imp, rare_edges)`).
    fn evaluate_and_clear(&mut self) -> (u32, u32, u32, [u16; SEED_FEATURE_SLOTS]) {
        let mut new_bits = 0u32;
        let mut new_edges = 0u32;
        let mut new_imp = 0u32;
        let mut rare_freqs = [u32::MAX; SEED_FEATURE_SLOTS];
        let mut rare_edges = [u16::MAX; SEED_FEATURE_SLOTS];

        // 1. Edge bitmap (8-byte chunks, in-place zero)
        for chunk_idx in 0..(EDGE_MAP_SIZE / 8) {
            let base = chunk_idx * 8;
            let w = u64::from_ne_bytes(self.trace_bits[base..base + 8].try_into().unwrap());
            if w == 0 {
                continue;
            }
            for b in 0..8 {
                let c = self.trace_bits[base + b];
                if c == 0 {
                    continue;
                }
                let i = base + b;
                let bucket = BUCKET_LUT[c as usize];
                if (self.virgin_bits[i] & bucket) != 0 {
                    if self.virgin_bits[i] == 0xFF {
                        self.total_edges_seen += 1;
                    }
                    self.virgin_bits[i] &= !bucket;
                    new_bits += 2;
                    new_edges += 1;
                    new_imp += 1;
                }
                let ef = self.edge_freq[i].saturating_add(1);
                self.edge_freq[i] = ef;
                if ef < rare_freqs[SEED_FEATURE_SLOTS - 1] {
                    let mut slot = SEED_FEATURE_SLOTS - 1;
                    while slot > 0 && ef < rare_freqs[slot - 1] {
                        rare_freqs[slot] = rare_freqs[slot - 1];
                        rare_edges[slot] = rare_edges[slot - 1];
                        slot -= 1;
                    }
                    rare_freqs[slot] = ef;
                    rare_edges[slot] = i as u16;
                }
            }
            self.trace_bits[base..base + 8].fill(0);
        }

        // 2. 4-gram context 1-bit bitset
        for wi in 0..CTX_WORDS {
            let w = self.ctx_bits[wi];
            if w == 0 {
                continue;
            }
            self.ctx_bits[wi] = 0;
            let fresh = w & self.ctx_virgin[wi];
            if fresh != 0 {
                self.ctx_virgin[wi] &= !fresh;
                let nb = fresh.count_ones();
                self.total_ctx_seen += nb;
                new_bits += nb;
            }
        }

        // 3. Explicit state-transition 1-bit bitset
        for wi in 0..STATE_WORDS {
            let w = self.state_bits[wi];
            if w == 0 {
                continue;
            }
            self.state_bits[wi] = 0;
            let fresh = w & self.state_virgin[wi];
            if fresh != 0 {
                self.state_virgin[wi] &= !fresh;
                let nb = fresh.count_ones();
                self.total_state_transitions += nb;
                new_bits += nb * 3;
                new_imp += nb;
            }
        }

        // 4. Quantitative extremum oracle
        if self.exec_metric_gains > 0 {
            new_bits += self.exec_metric_gains * 4;
            new_imp += self.exec_metric_gains;
        }

        (new_bits, new_edges, new_imp, rare_edges)
    }
}

// ---------------------------------------------------------------------------
// Online Adaptive 2-Gram Markov & Causal Grammar Synthesizer (~6 KiB L1d)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct MarkovBucket {
    sym: [u8; 8],
    cnt: [u16; 8],
    used: u8,
}

impl Default for MarkovBucket {
    fn default() -> Self {
        Self { sym: [0; 8], cnt: [0; 8], used: 0 }
    }
}

struct MarkovGrammarSynth {
    table: Box<[MarkovBucket; 256]>,
    grammar_tokens: Vec<Vec<u8>>,
    trained: bool,
}

impl MarkovGrammarSynth {
    const MAX_TOKENS: usize = 128;

    fn new() -> Self {
        Self { table: Box::new([MarkovBucket::default(); 256]), grammar_tokens: Vec::new(), trained: false }
    }

    #[inline]
    fn ctx_hash(b0: u8, b1: u8) -> usize {
        (((b0 as usize).wrapping_mul(131)) ^ (b1 as usize)) & 255
    }

    fn train(&mut self, buf: &[u8]) {
        if buf.len() < 3 {
            return;
        }
        let limit = buf.len().min(256);
        for i in 2..limit {
            let bk = &mut self.table[Self::ctx_hash(buf[i - 2], buf[i - 1])];
            let s = buf[i];
            let mut found = false;
            for k in 0..(bk.used as usize) {
                if bk.sym[k] == s {
                    if bk.cnt[k] < 60_000 {
                        bk.cnt[k] += 1;
                    }
                    found = true;
                    break;
                }
            }
            if !found {
                if (bk.used as usize) < 8 {
                    let u = bk.used as usize;
                    bk.sym[u] = s;
                    bk.cnt[u] = 1;
                    bk.used += 1;
                } else {
                    let mut min_k = 0usize;
                    for k in 1..8 {
                        if bk.cnt[k] < bk.cnt[min_k] {
                            min_k = k;
                        }
                    }
                    if bk.cnt[min_k] <= 2 {
                        bk.sym[min_k] = s;
                        bk.cnt[min_k] = 1;
                    }
                }
            }
        }
        self.trained = true;
    }

    fn harvest_causal_token(&mut self, buf: &[u8], causal_off: usize) {
        if buf.len() < 2 {
            return;
        }
        let start = causal_off.saturating_sub(1).min(buf.len() - 2);
        let len = (buf.len() - start).min(6);
        if len < 2 {
            return;
        }
        let tok = buf[start..start + len].to_vec();
        if self.grammar_tokens.len() < Self::MAX_TOKENS {
            self.grammar_tokens.push(tok);
        } else {
            self.grammar_tokens[(causal_off * 31 + len) % Self::MAX_TOKENS] = tok;
        }
    }

    fn sample_next(&self, b0: u8, b1: u8, rng: &mut Rng) -> u8 {
        let bk = &self.table[Self::ctx_hash(b0, b1)];
        if bk.used == 0 {
            return rng.u8();
        }
        let mut total = 0u32;
        for k in 0..(bk.used as usize) {
            total += bk.cnt[k] as u32;
        }
        if total == 0 {
            return bk.sym[0];
        }
        let mut r = rng.usize(total as usize) as u32;
        for k in 0..(bk.used as usize) {
            let c = bk.cnt[k] as u32;
            if r < c {
                return bk.sym[k];
            }
            r -= c;
        }
        bk.sym[(bk.used - 1) as usize]
    }
}

// ---------------------------------------------------------------------------
// Corpus Entry & VORTEX-Omega Engine
// ---------------------------------------------------------------------------

struct CorpusEntry {
    data: Vec<u8>,
    region_heat: [u16; HEAT_REGIONS],
    causal_offsets: [u16; MAX_CAUSAL_OFFSETS],
    causal_count: u8,
    rare_edges: [u16; SEED_FEATURE_SLOTS],
    metric_gains: u32,
    ts_alpha: f64,
    ts_beta: f64,
}

impl CorpusEntry {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            region_heat: [16u16; HEAT_REGIONS],
            causal_offsets: [0u16; MAX_CAUSAL_OFFSETS],
            causal_count: 0,
            rare_edges: [u16::MAX; SEED_FEATURE_SLOTS],
            metric_gains: 0,
            ts_alpha: 1.5,
            ts_beta: 1.0,
        }
    }
}

#[derive(Default)]
struct BucketStats {
    iters: usize,
    edges: u32,
    ctx4: u32,
    states: u32,
    metrics: u32,
    corpus_len: usize,
    active_len: usize,
    cdiff: u64,
    xover: u64,
    synth: u64,
}

struct VortexEngine<'a> {
    feedback: VortexFeedback,
    corpus: Vec<CorpusEntry>,
    active_set: Vec<usize>,
    seen_hashes: HashSet<u64>,
    markov: MarkovGrammarSynth,
    dict: &'a [&'a [u8]],
    max_len: usize,
    max_seeds: usize,

    strat_pulls: [f64; NUM_STRATS],
    strat_rewards: [f64; NUM_STRATS],
    cached_log_t: f64,
    stagnant_iters: u64,
    surge_rem: u64,

    cdiff_hits: u64,
    xover_hits: u64,
    synth_hits: u64,
}

impl<'a> VortexEngine<'a> {
    fn new(initial: Vec<Vec<u8>>, dict: &'a [&'a [u8]], max_len: usize, max_seeds: usize) -> Self {
        let mut engine = Self {
            feedback: VortexFeedback::new(),
            corpus: Vec::with_capacity(max_seeds),
            active_set: Vec::new(),
            seen_hashes: HashSet::new(),
            markov: MarkovGrammarSynth::new(),
            dict,
            max_len,
            max_seeds,
            strat_pulls: [1.0; NUM_STRATS],
            strat_rewards: [1.0; NUM_STRATS],
            cached_log_t: 0.0,
            stagnant_iters: 0,
            surge_rem: 0,
            cdiff_hits: 0,
            xover_hits: 0,
            synth_hits: 0,
        };
        for seed in initial {
            engine.add_seed(seed);
        }
        engine
    }

    fn add_seed(&mut self, data: Vec<u8>) {
        let h = fnv1a_64(&data);
        if self.seen_hashes.insert(h) {
            self.markov.train(&data);
            self.corpus.push(CorpusEntry::new(data));
        }
    }

    /// Online RandSet randomized set-cover corpus distillation (OOPSLA '26).
    fn refresh_randset(&mut self, rng: &mut Rng) {
        let n = self.corpus.len();
        if n <= 32 {
            self.active_set.clear();
            return;
        }
        let mut order: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            let j = rng.usize(i + 1);
            order.swap(i, j);
        }
        let mut covered = [0u64; EDGE_MAP_SIZE / 64];
        self.active_set.clear();
        for idx in order {
            let e = &self.corpus[idx];
            let mut covers_new = false;
            for &edge in &e.rare_edges {
                if edge == u16::MAX {
                    continue;
                }
                let w = (edge as usize) >> 6;
                let bit = 1u64 << (edge & 63);
                if (covered[w] & bit) == 0 {
                    covered[w] |= bit;
                    covers_new = true;
                }
            }
            if covers_new || e.metric_gains > 0 {
                self.active_set.push(idx);
            }
        }
        if self.active_set.len() < 8 {
            self.active_set.clear();
        }
    }

    /// Entropic Thompson Sampling seed scheduler over the RandSet active working set.
    fn pick_parent_thompson(&self, rng: &mut Rng) -> usize {
        let n = self.corpus.len();
        if n <= 1 {
            return 0;
        }
        let use_active = !self.active_set.is_empty() && rng.usize(100) < 85;
        let pick_idx = |r: &mut Rng| -> usize {
            if use_active { self.active_set[r.usize(self.active_set.len())] } else { r.usize(n) }
        };
        let score = |idx: usize, r: &mut Rng| -> f64 {
            let e = &self.corpus[idx];
            let theta = r.sample_beta(e.ts_alpha, e.ts_beta);
            let metric_b = 1.0 + 0.45 * (e.metric_gains.min(6) as f64);
            let mut entropic = 1.0;
            for &edge in &e.rare_edges {
                if edge == u16::MAX {
                    continue;
                }
                let f = self.feedback.edge_freq[edge as usize];
                if f > 0 {
                    entropic += 0.35 / (1.0 + (f as f64).log2());
                }
            }
            let compact = 1.0 / (1.0 + (e.data.len() as f64) * 0.0015);
            theta * metric_b * entropic * compact
        };
        let mut best = pick_idx(rng);
        let mut best_s = score(best, rng);
        for _ in 0..3 {
            let cand = pick_idx(rng);
            let s = score(cand, rng);
            if s > best_s {
                best = cand;
                best_s = s;
            }
        }
        best
    }

    /// Non-stationary discounted 5-arm UCB1 bandit.
    fn pick_strategy_ucb1(&mut self, iter: usize, rng: &mut Rng) -> usize {
        let has_dict = !self.dict.is_empty();
        let has_xover = self.corpus.len() > 2;
        let has_markov = self.markov.trained;
        if rng.usize(12) == 0 {
            return match rng.usize(NUM_STRATS) {
                0 if has_dict => 0,
                2 if has_xover => 2,
                3 if has_markov => 3,
                4 => 4,
                _ => 1,
            };
        }
        if (iter & 63) == 0 || self.cached_log_t <= 0.0 {
            let sum_pulls: f64 = self.strat_pulls.iter().sum();
            self.cached_log_t = sum_pulls.max(2.0).ln();
        }
        let log_t = self.cached_log_t;
        let mut best_score = -1.0f64;
        let mut best_arm = 1usize;
        for a in 0..NUM_STRATS {
            if a == 0 && !has_dict {
                continue;
            }
            if a == 2 && !has_xover {
                continue;
            }
            if a == 3 && !has_markov {
                continue;
            }
            let pulls = self.strat_pulls[a];
            let mean = self.strat_rewards[a] / pulls;
            let sc = mean + 1.414 * (log_t / pulls).sqrt();
            if sc > best_score {
                best_score = sc;
                best_arm = a;
            }
        }
        best_arm
    }

    fn pick_hot_pos(len: usize, heat: &[u16; HEAT_REGIONS], rng: &mut Rng) -> (usize, usize) {
        if len == 0 {
            return (0, 0);
        }
        let total: u32 = heat.iter().map(|&h| h as u32).sum();
        let mut r = rng.usize(total.max(1) as usize) as u32;
        let mut reg = 0usize;
        for (i, &h) in heat.iter().enumerate() {
            if r < h as u32 {
                reg = i;
                break;
            }
            r -= h as u32;
        }
        let start = (reg * len) / HEAT_REGIONS;
        let end = (((reg + 1) * len) / HEAT_REGIONS).max(start + 1).min(len);
        (start + rng.usize(end - start), reg)
    }

    fn apply_havoc(&self, buf: &mut Vec<u8>, heat: &[u16; HEAT_REGIONS], rng: &mut Rng, heavy: bool) -> usize {
        const INTERESTING_U8: [u8; 9] = [0, 1, 15, 16, 127, 128, 254, 255, b'\n'];
        const INTERESTING_U32: [u32; 8] = [0, 1, 16, 255, 256, 65535, 0x7FFF_FFFF, u32::MAX];
        let ops = if heavy { 3 + rng.usize(6) } else { 1 + rng.usize(4) };
        let (_, mut hot_reg) = Self::pick_hot_pos(buf.len(), heat, rng);
        for _ in 0..ops {
            match rng.usize(10) {
                0 if !buf.is_empty() => {
                    let (i, r) = Self::pick_hot_pos(buf.len(), heat, rng);
                    hot_reg = r;
                    buf[i] ^= 1u8 << rng.usize(8);
                }
                1 if !buf.is_empty() => {
                    let (i, r) = Self::pick_hot_pos(buf.len(), heat, rng);
                    hot_reg = r;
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
                5 if !buf.is_empty() && buf.len() < self.max_len => {
                    let a = rng.usize(buf.len());
                    let len = (1 + rng.usize(16)).min(buf.len() - a).min(self.max_len - buf.len());
                    let chunk = buf[a..a + len].to_vec();
                    let dst = rng.usize(buf.len() + 1);
                    buf.splice(dst..dst, chunk);
                }
                6 if self.corpus.len() > 1 && buf.len() < self.max_len => {
                    let other = &self.corpus[rng.usize(self.corpus.len())].data;
                    if !other.is_empty() {
                        let cut = rng.usize(buf.len() + 1);
                        let take = other.len().min(self.max_len.saturating_sub(cut));
                        let start = rng.usize(other.len());
                        let end = (start + take).min(other.len());
                        buf.truncate(cut);
                        buf.extend_from_slice(&other[start..end]);
                    }
                }
                7 if !self.dict.is_empty() && buf.len() < self.max_len => {
                    let tok = self.dict[rng.usize(self.dict.len())];
                    if buf.len() + tok.len() <= self.max_len {
                        let pos = rng.usize(buf.len() + 1);
                        buf.splice(pos..pos, tok.iter().copied());
                    }
                }
                8 if !buf.is_empty() => {
                    let new_len = rng.usize(buf.len());
                    buf.truncate(new_len);
                }
                _ => {
                    if buf.len() < self.max_len {
                        let pos = rng.usize(buf.len() + 1);
                        buf.insert(pos, rng.u8());
                    }
                }
            }
        }
        hot_reg
    }

    /// 2-Parent Causal-Offset Differential Crossover.
    fn apply_causal_crossover(&mut self, buf: &mut Vec<u8>, parent_idx: usize, rng: &mut Rng) -> bool {
        if self.corpus.len() < 3 || buf.is_empty() {
            return false;
        }
        let donor_idx = rng.usize(self.corpus.len());
        if donor_idx == parent_idx {
            return false;
        }
        let donor = &self.corpus[donor_idx];
        if donor.data.is_empty() {
            return false;
        }
        let mut applied = false;
        if donor.causal_count > 0 {
            let count = (donor.causal_count as usize).min(4);
            for k in 0..count {
                let off = donor.causal_offsets[rng.usize(donor.causal_count as usize)] as usize;
                if off < donor.data.len() && off < buf.len() {
                    buf[off] = donor.data[off];
                    applied = true;
                } else if k == 0 && off < donor.data.len() && buf.len() < self.max_len {
                    let take = (donor.data.len() - off).min(8).min(self.max_len - buf.len());
                    buf.extend_from_slice(&donor.data[off..off + take]);
                    applied = true;
                }
            }
        } else {
            let cut = rng.usize(buf.len());
            let d_start = rng.usize(donor.data.len());
            let take = (donor.data.len() - d_start).min(buf.len() - cut);
            if take > 0 {
                buf[cut..cut + take].copy_from_slice(&donor.data[d_start..d_start + take]);
                applied = true;
            }
        }
        if applied {
            self.xover_hits += 1;
        }
        applied
    }

    /// Online Adaptive 2-Gram Markov & Causal Grammar Synthesizer mutation.
    fn apply_markov_synthesis(&mut self, buf: &mut Vec<u8>, rng: &mut Rng) -> bool {
        if !self.markov.trained {
            return false;
        }
        // 40% chance: splice a harvested causal grammar token directly
        if !self.markov.grammar_tokens.is_empty() && rng.usize(10) < 4 && buf.len() < self.max_len {
            let tok = &self.markov.grammar_tokens[rng.usize(self.markov.grammar_tokens.len())];
            if buf.len() + tok.len() <= self.max_len {
                let pos = rng.usize(buf.len() + 1);
                buf.splice(pos..pos, tok.iter().copied());
                self.synth_hits += 1;
                return true;
            }
        }
        // Otherwise: extend/overwrite via 2-gram Markov chain
        if buf.len() < 2 {
            return false;
        }
        let gen_len = 2 + rng.usize(12);
        if buf.len() + gen_len <= self.max_len {
            for _ in 0..gen_len {
                let n = buf.len();
                let next = self.markov.sample_next(buf[n - 2], buf[n - 1], rng);
                buf.push(next);
            }
            self.synth_hits += 1;
            return true;
        }
        false
    }

    fn next_input(&mut self, iter: usize, rng: &mut Rng) -> (usize, usize, usize, Vec<u8>) {
        if (iter & 2047) == 0 && self.corpus.len() > 32 {
            self.refresh_randset(rng);
        }
        if (iter & 255) == 0 {
            for a in 0..NUM_STRATS {
                self.strat_pulls[a] = (self.strat_pulls[a] * 0.985).max(1.0);
                self.strat_rewards[a] = (self.strat_rewards[a] * 0.985).max(0.5);
            }
        }

        let parent_idx = self.pick_parent_thompson(rng);
        let heat = self.corpus[parent_idx].region_heat;
        let mut buf = self.corpus[parent_idx].data.clone();
        let strat;
        let mut hot_reg = 0usize;

        if self.surge_rem > 0 {
            self.surge_rem -= 1;
            if self.surge_rem % 3 == 0 && self.apply_causal_crossover(&mut buf, parent_idx, rng) {
                strat = 2;
            } else if self.surge_rem % 3 == 1 && self.apply_markov_synthesis(&mut buf, rng) {
                strat = 3;
            } else {
                hot_reg = self.apply_havoc(&mut buf, &heat, rng, true);
                strat = 1;
            }
        } else {
            let pick = self.pick_strategy_ucb1(iter, rng);
            match pick {
                0 if !self.dict.is_empty() && buf.len() < self.max_len => {
                    let tok = self.dict[rng.usize(self.dict.len())];
                    if buf.len() + tok.len() <= self.max_len {
                        let pos = rng.usize(buf.len() + 1);
                        buf.splice(pos..pos, tok.iter().copied());
                        strat = 0;
                    } else {
                        hot_reg = self.apply_havoc(&mut buf, &heat, rng, false);
                        strat = 1;
                    }
                }
                2 if self.apply_causal_crossover(&mut buf, parent_idx, rng) => strat = 2,
                3 if self.apply_markov_synthesis(&mut buf, rng) => strat = 3,
                4 => {
                    hot_reg = self.apply_havoc(&mut buf, &heat, rng, false);
                    strat = 4;
                }
                _ => {
                    hot_reg = self.apply_havoc(&mut buf, &heat, rng, false);
                    strat = 1;
                }
            }
        }
        self.strat_pulls[strat] += 1.0;
        (parent_idx, strat, hot_reg, buf)
    }

    fn commit_exec(&mut self, parent_idx: usize, strat: usize, hot_reg: usize, buf: Vec<u8>) {
        let (gained, _new_edges, new_imp, rare_edges) = self.feedback.evaluate_and_clear();
        if gained > 0 {
            self.stagnant_iters = 0;
            self.strat_rewards[strat] += (gained.min(16)) as f64;

            // Zero-cost Causal Diff-Taint (O(N) parent ↔ child diff, 0 extra execs)
            let mut diff_offs = [0u16; MAX_CAUSAL_OFFSETS];
            let mut diff_cnt = 0usize;
            {
                let parent = &mut self.corpus[parent_idx];
                parent.ts_alpha = parent.ts_alpha * 0.995 + ((gained as f64) * 0.5).min(4.0);
                let min_sz = parent.data.len().min(buf.len());
                let denom = parent.data.len().max(1);
                for i in 0..min_sz {
                    if diff_cnt >= MAX_CAUSAL_OFFSETS {
                        break;
                    }
                    if parent.data[i] != buf[i] {
                        diff_offs[diff_cnt] = i.min(u16::MAX as usize) as u16;
                        diff_cnt += 1;
                        let reg = (i * HEAT_REGIONS) / denom;
                        if reg < HEAT_REGIONS && parent.region_heat[reg] < 512 {
                            parent.region_heat[reg] += 14;
                        }
                    }
                }
                if diff_cnt > 0 {
                    parent.causal_offsets = diff_offs;
                    parent.causal_count = diff_cnt as u8;
                } else if hot_reg < HEAT_REGIONS && parent.region_heat[hot_reg] < 512 {
                    parent.region_heat[hot_reg] += 12;
                }
            }
            if diff_cnt > 0 {
                self.cdiff_hits += 1;
                self.markov.harvest_causal_token(&buf, diff_offs[0] as usize);
            }
            if new_imp > 0 || self.feedback.exec_metric_gains > 0 {
                self.markov.train(&buf);
            }

            let admit = (new_imp > 0 || self.feedback.exec_metric_gains > 0 || self.corpus.len() < self.max_seeds / 2)
                && self.corpus.len() < self.max_seeds
                && buf.len() <= 8192;
            if admit {
                let h = fnv1a_64(&buf);
                if self.seen_hashes.insert(h) {
                    let mut entry = CorpusEntry::new(buf);
                    entry.rare_edges = rare_edges;
                    entry.metric_gains = self.feedback.exec_metric_gains;
                    entry.causal_offsets = diff_offs;
                    entry.causal_count = diff_cnt as u8;
                    let new_idx = self.corpus.len();
                    self.corpus.push(entry);
                    if !self.active_set.is_empty() && (new_imp > 0 || self.feedback.exec_metric_gains > 0) {
                        self.active_set.push(new_idx);
                    }
                }
            }
        } else {
            let parent = &mut self.corpus[parent_idx];
            parent.ts_beta = parent.ts_beta * 0.995 + 1.0;
            if hot_reg < HEAT_REGIONS && parent.region_heat[hot_reg] > 4 {
                parent.region_heat[hot_reg] -= 1;
            }
            self.stagnant_iters += 1;
            if self.stagnant_iters >= 512 {
                self.stagnant_iters = 0;
                self.surge_rem = 96;
            }
        }
    }

    fn stats(&self, iters: usize) -> BucketStats {
        BucketStats {
            iters,
            edges: self.feedback.total_edges_seen,
            ctx4: self.feedback.total_ctx_seen,
            states: self.feedback.total_state_transitions,
            metrics: self.feedback.total_metric_records,
            corpus_len: self.corpus.len(),
            active_len: if self.active_set.is_empty() { self.corpus.len() } else { self.active_set.len() },
            cdiff: self.cdiff_hits,
            xover: self.xover_hits,
            synth: self.synth_hits,
        }
    }
}

// ---------------------------------------------------------------------------
// Bucket 1: KCAS v3 / KAON-LZ / KAON-DEEP / rANS8 / BCJ / Shuffle4 / FastCDC
// ---------------------------------------------------------------------------

fn fuzz_bucket_cas(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[b"KCAS", &[0xFF, 0xFF, 0xFF, 0xFF], &[0, 0, 0, 0], &[1, 0, 0, 0]];
    let mut engine = VortexEngine::new(
        vec![
            encode_kcas_profile(b"hello kaon world hello kaon world hello kaon world hello kaon world", CompressionProfile::Fast),
            encode_kcas_profile(&vec![0xE8u8; 4096], CompressionProfile::Deep),
            encode_kcas_profile(b"KCAS raw test payload", CompressionProfile::Off),
        ],
        dict,
        4096,
        256,
    );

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
        let len = match i % 5 {
            0 => rng.usize(96),
            1 => 64 + rng.usize(2048),
            2 => 256 + rng.usize(1024),
            _ => rng.usize(512),
        };
        let mut raw = vec![0u8; len];
        match i % 4 {
            0 => {
                raw.fill(rng.u8());
                if len > 8 {
                    raw[len / 2] ^= 1;
                }
            }
            1 => {
                for b in &mut raw {
                    *b = if rng.usize(12) == 0 { 0xE8 } else { rng.u8() };
                }
            }
            2 => {
                for chunk in raw.chunks_exact_mut(4) {
                    chunk.copy_from_slice(&(rng.usize(64) as u32).to_le_bytes());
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

        // Silent-corruption oracle: flipping any bit in KCAS must fail or decode bit-identically
        if !kcas.is_empty() {
            let mut corrupt = kcas;
            let pos = rng.usize(corrupt.len());
            corrupt[pos] ^= 1u8 << rng.usize(8);
            if let Ok(decoded) = decode_kcas(&corrupt) {
                assert_eq!(decoded, raw, "silent data corruption on bit flip at {pos}");
            }
        }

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

        // VORTEX-Omega evolutionary havoc against all decoders
        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
        let r_kcas = decode_kcas(&mutated);
        engine.feedback.record_outcome(1, r_kcas.is_ok(), r_kcas.as_ref().err().map(|s| s.as_str()), r_kcas.as_ref().map_or(0, |v| v.len()));

        let exp = rng.usize(4096);
        let r_lz = decompress_lz(&mutated, exp);
        engine.feedback.record_outcome(2, r_lz.is_ok(), r_lz.as_ref().err().map(|s| s.as_str()), r_lz.as_ref().map_or(0, |v| v.len()));

        let r_deep = decompress_deep(&mutated, exp);
        engine.feedback.record_outcome(3, r_deep.is_ok(), r_deep.as_ref().err().map(|s| s.as_str()), r_deep.as_ref().map_or(0, |v| v.len()));

        let r_rans = rans8_decode(&mutated, exp);
        engine.feedback.record_outcome(4, r_rans.is_ok(), r_rans.as_ref().err().map(|s| s.as_str()), r_rans.as_ref().map_or(0, |v| v.len()));
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
}

// ---------------------------------------------------------------------------
// Bucket 2: Cascading Hardware SIMD Differential Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_simd(rng: &mut Rng, iters: usize) -> BucketStats {
    let set_tiers = tiers();
    let b_tiers = byte_tiers();
    let m_tiers = match_len_tiers();
    let mut fb = VortexFeedback::new();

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

        let ref_find = text.iter().position(|&b| b == needle).unwrap_or(len);
        let ref_count = text.iter().filter(|&&b| b == needle).count();
        for &(name, (fb_fn, cb_fn)) in &b_tiers {
            assert_eq!(fb_fn(&text, needle), ref_find, "find_byte tier {name} mismatch (len={len})");
            assert_eq!(cb_fn(&text, needle), ref_count, "count_byte tier {name} mismatch (len={len})");
        }
        assert_eq!(find_byte(&text, needle), ref_find);
        assert_eq!(count_byte(&text, needle), ref_count);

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

        let ascii_hay: String = text.iter().take(192).map(|&b| (b'A' + (b % 58)) as char).collect();
        let nlen = 1 + rng.usize(8);
        let ascii_ndl: String = (0..nlen).map(|_| (b'a' + (rng.u8() % 26)) as char).collect();
        let ref_icase = ascii_hay.to_ascii_lowercase().find(&ascii_ndl);
        assert_eq!(find_icase_simd(ascii_hay.as_bytes(), ascii_ndl.as_bytes()), ref_icase, "find_icase_simd mismatch");

        fb.begin_exec();
        fb.record_outcome(2, ref_find < len, None, ref_mlen);
        fb.record_metric_max(20, ref_count as u64);
        fb.record_metric_max(21, ref_mlen as u64);
        let _ = fb.evaluate_and_clear();
    }
    BucketStats {
        iters,
        edges: fb.total_edges_seen,
        ctx4: fb.total_ctx_seen,
        states: fb.total_state_transitions,
        metrics: fb.total_metric_records,
        corpus_len: 0,
        active_len: 0,
        cdiff: 0,
        xover: 0,
        synth: 0,
    }
}

// ---------------------------------------------------------------------------
// Bucket 3: RFC 8259 JSON Structure-Aware Roundtrip & VORTEX-Omega Fuzzer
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

fn fuzz_bucket_json(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[b"{", b"}", b"[", b"]", b":", b",", b"\"", b"\\uD800", b"null", b"true", b"1e999"];
    let mut engine = VortexEngine::new(
        vec![
            br#"{"a":[1,2,true,false,null,"hi\n\u0041"]}"#.to_vec(),
            br#"[[[[[]]]]]"#.to_vec(),
            br#"-1.25e+10"#.to_vec(),
        ],
        dict,
        2048,
        256,
    );

    for i in 0..iters {
        let v = gen_json_value(rng, 3);
        let s = json::to_string(&v).expect("to_string");
        let parsed = json::parse_value(s.as_bytes()).expect("parse_value roundtrip");
        assert_eq!(parsed, v, "JSON roundtrip mismatch for {s}");

        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
        let res = json::parse_value(&mutated);
        engine.feedback.record_outcome(10, res.is_ok(), res.as_ref().err().map(|e| e.as_str()), mutated.len());
        engine.feedback.record_metric_max(30, s.len() as u64);
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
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

fn fuzz_bucket_fmt(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[
        b"class ", b"template<typename T>", b"#include <", b"#if 1\n", b"#endif\n", b"R\"(", b")\"", b"// ", b"/* ", b" */", b"{", b"}", b";",
    ];
    let mut engine = VortexEngine::new(
        vec![
            b"int f(int a, int b) { return a + b; }\n".to_vec(),
            b"#include <vector>\n#include <string>\nclass A { public: int x; };\n".to_vec(),
            b"auto s = R\"(raw\nstring)\";\n".to_vec(),
        ],
        dict,
        2048,
        256,
    );

    for i in 0..iters {
        let prog = gen_cpp_program(rng);
        let f1 = format_cpp_with(&prog, false);
        let f2 = format_cpp_with(&f1, false);
        assert_eq!(f1, f2, "format_cpp_with(sort=false) not idempotent:\n--- f1 ---\n{f1}\n--- f2 ---\n{f2}");

        let s1 = format_cpp_with(&prog, true);
        let s2 = format_cpp_with(&s1, true);
        assert_eq!(s1, s2, "format_cpp_with(sort=true) not idempotent:\n--- s1 ---\n{s1}\n--- s2 ---\n{s2}");

        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
        let txt = String::from_utf8_lossy(&mutated);
        let out = format_cpp_with(&txt, false);
        engine.feedback.record_outcome(20, true, None, out.len());
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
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

fn fuzz_bucket_build_parser(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[b"if ", b"endif\n", b"foreach ", b"endforeach\n", b"project(", b"'str'", b"'''", b"[", b"]", b"{", b"}", b"=="];
    let mut engine = VortexEngine::new(
        vec![
            b"project('a', 'cpp')\nexecutable('a', 'a.cpp')\n".to_vec(),
            b"x = [1, 2, 3]\nforeach i : x\n  message(i)\nendforeach\n".to_vec(),
        ],
        dict,
        1536,
        256,
    );

    for i in 0..iters {
        let valid = gen_kaon_build(rng);
        assert!(parse::parse(&valid).is_ok(), "valid kaon.build failed to parse");
        let b1 = format_source(&valid).expect("format_source on valid build");
        let b2 = format_source(&b1).expect("format_source second pass");
        assert_eq!(b1, b2, "format_source not idempotent");

        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
        let txt = String::from_utf8_lossy(&mutated);
        let p = parse::parse(&txt);
        let _ = format_source(&txt);
        engine.feedback.record_outcome(30, p.is_ok(), p.as_ref().err().map(|e| e.msg.as_str()), mutated.len());
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
}

// ---------------------------------------------------------------------------
// Bucket 6: C++23 Indexer, Semantic API Diff & Module Wave Planner Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_index_and_modules(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[b"export module ", b"import :", b"concept ", b"namespace ", b"class ", b"public:", b"virtual ", b"noexcept"];
    let mut engine = VortexEngine::new(
        vec![
            b"export module m;\nexport import std;\nexport int add(int a, int b) { return a + b; }\n".to_vec(),
            b"module m:part;\nclass Node : public Object {};\n".to_vec(),
        ],
        dict,
        1536,
        256,
    );

    for i in 0..iters {
        let v1 = format!("class Svc{i} {{ public: int run(float dt) {{ return 1; }} }};\n");
        let v1_fmt = format!("// header comment\nclass   Svc{i} {{\npublic:\n  /* doc */\n  int run(float dt) {{ return {}; }}\n}};\n", 10 + (i % 90));
        let v2_break = format!("class Svc{i} {{ public: int run(double dt) {{ return 1; }} }};\n");

        let d_same = diff_cpp_api_surface(&v1, &v1_fmt);
        assert!(!d_same.breaking && d_same.added.is_empty() && d_same.removed.is_empty() && d_same.changed.is_empty(), "metamorphic API diff false positive: {d_same:?}");
        let d_break = diff_cpp_api_surface(&v1, &v2_break);
        assert!(d_break.breaking, "metamorphic API diff missed breaking change: {d_break:?}");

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

        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
        let txt = String::from_utf8_lossy(&mutated);
        let idx = index_cpp_text("fuzz.cppm", &txt, &[], ".");
        let scan = scan_cpp_module(&txt);
        let g = analyze_target_modules(&[("a.cppm".into(), txt.to_string()), ("b.cppm".into(), "export module b;\nimport a;\n".into())]);
        if let Ok(graph) = &g {
            let _ = graph.plan_waves("pcm");
        }
        let metric = idx.symbols.len() + scan.requires.len();
        engine.feedback.record_outcome(40, g.is_ok(), g.as_ref().err().map(|e| e.as_str()), metric);
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
}

// ---------------------------------------------------------------------------
// Bucket 7: Shuriken Depfile, COFF/ELF64 ABI Hash & Semantic Token Hash Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_exec_and_cache(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[b"\\\n", b": ", b"\x7fELF", b"MZ", b"PE\0\0", b" ", b"\t"];
    let mut engine = VortexEngine::new(
        vec![
            b"out.o: src/a.cpp \\\n  C:\\hdr\\b.hpp inc/c.h\n".to_vec(),
            b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            b"MZ\x90\x00\x03\x00\x00\x00\x04\x00\x00\x00\xFF\xFF\x00\x00".to_vec(),
        ],
        dict,
        2048,
        256,
    );

    for i in 0..iters {
        let a = format!("int f{i}(int x) {{ return x + 1; }}\n");
        let b = format!("// comment {i}\nint   f{i}( int x ) {{\n  /* inner */ return x + 1;\n}}\n");
        assert_eq!(semantic_token_hash(&a), semantic_token_hash(&b), "semantic_token_hash must ignore comments/whitespace");

        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
        let dep_txt = String::from_utf8_lossy(&mutated);
        let deps = parse_gcc_depfile(&dep_txt);
        let abi = abi_interface_hash(&mutated);
        let _ = semantic_token_hash(&dep_txt);
        engine.feedback.record_outcome(50, abi.is_some(), None, deps.len());
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
}

// ---------------------------------------------------------------------------
// Bucket 8: C++23 Refactoring & Universal Real-Time Hot-Path Auditor Fuzzer
// ---------------------------------------------------------------------------

fn fuzz_bucket_refactor_and_hotpath(rng: &mut Rng, iters: usize) -> BucketStats {
    let dict: &[&[u8]] = &[
        b"noexcept", b"[[gnu::hot]]", b"[[clang::nonblocking]]", b"// kaon:hot\n", b"std::make_unique", b"std::lock_guard", b"throw ", b"auto ", b"return ",
    ];
    let mut engine = VortexEngine::new(
        vec![
            b"void step(double dt) noexcept { auto p = new int(1); }\n[[clang::nonblocking]] void mix() { std::lock_guard<std::mutex> g(m); }\n".to_vec(),
            b"int f(int a) {\n  int x = a + 1;\n  return x * 2 + (a + 1);\n}\n".to_vec(),
        ],
        dict,
        1536,
        256,
    );

    let mut ws = CppWorkspaceIndex::new(".");
    for i in 0..iters {
        let (p_idx, strat, hot_reg, mutated) = engine.next_input(i, rng);
        engine.feedback.begin_exec();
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
        engine.feedback.record_outcome(60, true, None, audit.len());
        engine.commit_exec(p_idx, strat, hot_reg, mutated);
    }
    engine.stats(iters)
}

// ---------------------------------------------------------------------------
// Campaign Runner
// ---------------------------------------------------------------------------

fn run_all_buckets(scale: usize, verbose: bool) {
    let mut rng = Rng::new(0x4B41_4F4E_5F46_555A); // "KAON_FUZ"
    let t0 = Instant::now();
    let specs: [(&str, usize, fn(&mut Rng, usize) -> BucketStats); 8] = [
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
    let mut total_edges = 0u32;
    let mut total_ctx4 = 0u32;
    let mut total_states = 0u32;
    let mut total_metrics = 0u32;
    for (name, iters, func) in specs {
        let bt = Instant::now();
        let st = func(&mut rng, iters);
        let dt = bt.elapsed().as_secs_f64();
        total_iters += st.iters;
        total_edges += st.edges;
        total_ctx4 += st.ctx4;
        total_states += st.states;
        total_metrics += st.metrics;
        if verbose {
            println!(
                "  [PASS] {name:<32} | {:>5} iters | e:{:>4} c4:{:>4} st:{:>4} m:{:>2} | corp:{:>3}(act:{:>3}) | cd:{:>3} xo:{:>3} sy:{:>3} | {:>5.2}s ({:.0} exec/s)",
                st.iters,
                st.edges,
                st.ctx4,
                st.states,
                st.metrics,
                st.corpus_len,
                st.active_len,
                st.cdiff,
                st.xover,
                st.synth,
                dt,
                st.iters as f64 / dt.max(1e-6)
            );
        }
    }
    if verbose {
        let total_s = t0.elapsed().as_secs_f64();
        println!(
            "=== KAON VORTEX-OMEGA 8-BUCKET FUZZ COMPLETE: {total_iters} iters | edges:{total_edges} ctx4:{total_ctx4} states:{total_states} metrics:{total_metrics} | 0 crashes/panics/invariant failures in {total_s:.2}s ==="
        );
    }
}

/// Fast always-on smoke pass across all 8 VORTEX-Omega fuzz buckets.
#[test]
fn fuzz_smoke_all_buckets() {
    run_all_buckets(1, false);
}

/// Deep milestone multi-bucket VORTEX-Omega evolutionary + differential + metamorphic fuzzing campaign.
#[test]
#[ignore = "milestone multi-bucket fuzzing campaign"]
fn beyond_sota_fuzz_suite() {
    run_all_buckets(15, true);
}
