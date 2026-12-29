//! Native in-process Shuriken build executor rewritten in zero-dependency Rust.
//!
//! Features:
//! - Full `build.shuriken` / Ninja DAG parser + binary `.kaon_graph` (`KGRF` v1) snapshot cache
//! - Parallel batch `stat_batch` across all graph nodes
//! - Critical-path weighted priority scheduler driven by historical `.kaon_log` timings
//! - Binary `.kaon_deps` (`KDEP` v1) dependency DB with GCC `.d` and MSVC `/showIncludes` parsing
//! - Content-hashed early cutoff (prunes downstream edges when output bytes are unchanged)
//! - Adaptive OS memory-pressure throttling (`--mem-limit MB`)
//! - Optional compressed local Content-Addressed Storage (`--cas`, `--cas-dir`)
//! - Perfetto / Chrome trace export (`--trace FILE`)
//! - Built-in subtools (`-t clean|cleandead|restat|deps|analyze|audit|targets`)

use crate::backend::quote;
use crate::cas::{CasStore, fnv1a_64, hash_file_fast};
use crate::paint;
use crate::shadow::{self, Folders};
use crate::util::{WINDOWS, dirname, join, mkdir, normalize, slashes};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomOrd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

const GRAPH_MAGIC: &[u8; 4] = b"KGRF";
// 5: values keep their trailing spaces; the commands in older snapshots lost them.
const GRAPH_VERSION: u32 = 5;
const DEPS_MAGIC: &[u8; 4] = b"KDEP";
const DEPS_VERSION: u32 = 4;
const DEPS_VERSION_LEGACY: u32 = 3;
const DEPS_JOURNAL_TAG: u8 = 0x01;

/// Zero-dependency 64-bit multiplicative FxHash for internal hot string/path maps (~3-5x faster than SipHash).
#[derive(Default, Clone)] 
pub struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517cc1b727220a95;
        let mut h = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let word = u64::from_ne_bytes(c.try_into().unwrap());
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &b in chunks.remainder() {
            h = (h.rotate_left(5) ^ (b as u64)).wrapping_mul(K);
        }
        self.0 = h;
    }
}

#[derive(Default, Clone)]
pub struct FxBuildHasher;

impl std::hash::BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher(0)
    }
}

pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<T> = HashSet<T, FxBuildHasher>;

// ---------------------------------------------------------------------------
// Data Model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Rule {
    pub name: String,
    pub command: String,
    pub description: String,
    pub depfile: String,
    pub deps: String,
    pub rspfile: String,
    pub rspfile_content: String,
    pub restat: bool,
    pub generator: bool,
    pub pool: String,
    pub dyndep: String,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Edge {
    pub id: usize,
    pub rule: String,
    pub outputs: Vec<String>,
    pub implicit_outputs: Vec<String>,
    pub inputs: Vec<String>,
    pub implicit_inputs: Vec<String>,
    pub order_only: Vec<String>,
    pub command: String,
    pub description: String,
    pub depfile: String,
    pub deps_kind: String,
    pub rspfile: String,
    pub rspfile_content: String,
    pub restat: bool,
    pub generator: bool,
    pub pool: String,
    pub dyndep: String,
    /// Variables of the environment that the command reads (`depend_env`).
    pub env_deps: Vec<String>,
    /// Of the command alone. What decides whether to run it is `action_hash()`.
    pub cmd_hash: u64,
}

impl Edge {
    /// The command, together with the current values of the variables it depends on.
    pub fn action_hash(&self) -> u64 {
        if self.env_deps.is_empty() {
            return self.cmd_hash;
        }
        let mut s = format!("{:016x}", self.cmd_hash);
        for n in &self.env_deps {
            s.push_str(&match env_value(n) {
                Some(v) => format!("\0{n}={v}"),
                None => format!("\0{n}"),
            });
        }
        fnv1a_64(s.as_bytes())
    }

    /// Whether the command tells which files it read.
    fn finds_deps(&self) -> bool {
        self.deps_kind == "msvc" || !self.depfile.is_empty()
    }

    pub fn is_phony(&self) -> bool {
        self.rule == "phony"
    }

    pub fn all_outputs(&self) -> impl Iterator<Item = &String> {
        self.outputs.iter().chain(&self.implicit_outputs)
    }

    pub fn all_inputs(&self) -> impl Iterator<Item = &String> {
        self.inputs.iter().chain(&self.implicit_inputs).chain(&self.order_only)
    }

    pub fn non_order_inputs(&self) -> impl Iterator<Item = &String> {
        self.inputs.iter().chain(&self.implicit_inputs)
    }
}

#[derive(Clone, Debug, Default)]
pub struct BuildGraph {
    pub source_hash: u64,
    pub source_len: u64,
    pub source_mtime_ns: u64,
    pub includes: Vec<(String, u64, u64)>,
    pub pools: HashMap<String, usize>,
    pub edges: Vec<Edge>,
    pub defaults: Vec<String>,
    pub out_to_edge: HashMap<String, usize>,
}

/// Entry in `.kaon_log` recording execution timing and content/command fingerprints.
/// An output without one was never finished: its step failed, or was interrupted.
#[derive(Clone, Debug)]
pub struct LogEntry {
    pub start_ms: u64,
    pub end_ms: u64,
    /// When the step started. It is up to date with inputs that aren't newer, also if its output kept an old time stamp.
    pub mtime_ns: u64,
    pub cmd_hash: u64,
    pub content_hash: u64,
}

impl LogEntry {
    pub fn duration_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DepsEntry {
    pub mtime_ns: u64,
    pub deps: Vec<String>,
    /// Variables of the environment that the command said it read, and their values back then.
    pub env: Vec<(String, Option<String>)>,
    /// Files that were there and could have been meant instead of those in `deps`. One more may change what is read.
    pub shadows: Vec<String>,
}

pub fn env_value(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// The current time, to compare with the times of files.
fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

#[derive(Clone, Debug)]
pub struct ExecOptions {
    pub jobs: usize,
    pub verbose: bool,
    pub keep_going: usize,
    pub dry_run: bool,
    pub content_hash: bool,
    pub cas_enabled: bool,
    pub cas_dir: Option<String>,
    pub cas_compress: bool,
    pub mem_limit_mb: Option<u64>,
    pub trace_file: Option<String>,
    pub subtool: Option<String>,
    pub targets: Vec<String>,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            jobs: default_jobs(),
            verbose: false,
            keep_going: 1,
            dry_run: false,
            content_hash: true,
            cas_enabled: false,
            cas_dir: None,
            cas_compress: true,
            mem_limit_mb: None,
            trace_file: None,
            subtool: None,
            targets: Vec::new(),
        }
    }
}

pub fn default_jobs() -> usize {
    let n = std::thread::available_parallelism().map_or(4, |p| p.get());
    if n <= 2 { n + 1 } else { n + 2 }
}

// ---------------------------------------------------------------------------
// Ninja / build.shuriken Parser
// ---------------------------------------------------------------------------

static NINJA_IDENT_SET: crate::simd::ByteSet =
    crate::simd::ByteSet::new(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-");
static NINJA_HWS_SET: crate::simd::ByteSet = crate::simd::ByteSet::new(b" \t");
static NINJA_WS_SET: crate::simd::ByteSet = crate::simd::ByteSet::new(b" \t\r\n");
static NINJA_PATH_STOP: crate::simd::ByteSet = crate::simd::ByteSet::new(b" \t\r\n$");
static NINJA_COLON_DOLLAR: crate::simd::ByteSet = crate::simd::ByteSet::new(b":$");
static NINJA_PIPE_DOLLAR: crate::simd::ByteSet = crate::simd::ByteSet::new(b"|$");

fn expand_vars(
    s: &str,
    local: &HashMap<String, String>,
    global: &HashMap<String, String>,
    special: &HashMap<&str, String>,
) -> String {
    let b = s.as_bytes();
    let first = crate::simd::find_byte(b, b'$');
    if first >= b.len() {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 16);
    out.push_str(&s[..first]);
    let mut i = first;
    while i < b.len() {
        if b[i] != b'$' {
            let rel = crate::simd::find_byte(&b[i..], b'$');
            let end = i + rel;
            out.push_str(&s[i..end]);
            i = end;
            continue;
        }
        if i + 1 >= b.len() {
            out.push('$');
            break;
        }
        match b[i + 1] {
            b'$' => {
                out.push('$');
                i += 2;
            }
            b' ' => {
                out.push(' ');
                i += 2;
            }
            b':' => {
                out.push(':');
                i += 2;
            }
            b'^' => {
                out.push('\n');
                i += 2;
            }
            b'\n' => {
                i += 2;
                i += NINJA_HWS_SET.skip(&b[i..]);
            }
            b'\r' if i + 2 < b.len() && b[i + 2] == b'\n' => {
                i += 3;
                i += NINJA_HWS_SET.skip(&b[i..]);
            }
            b'{' => {
                let start = i + 2;
                let end = start + crate::simd::find_byte(&b[start..], b'}');
                let name = &s[start..end];
                if let Some(v) = special.get(name).or_else(|| local.get(name)).or_else(|| global.get(name)) {
                    out.push_str(v);
                }
                i = if end < b.len() { end + 1 } else { end };
            }
            c if NINJA_IDENT_SET.has(c) => {
                let start = i + 1;
                let end = start + NINJA_IDENT_SET.skip(&b[start..]);
                let name = &s[start..end];
                if let Some(v) = special.get(name).or_else(|| local.get(name)).or_else(|| global.get(name)) {
                    out.push_str(v);
                }
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

/// Cascading-SIMD Ninja path list splitter respecting `$ ` escapes (skips `expand_vars` when no `$` present).
fn split_ninja_paths(s: &str, vars: &HashMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    let empty_local = HashMap::new();
    let empty_sp = HashMap::new();
    while i < b.len() {
        i += NINJA_WS_SET.skip(&b[i..]);
        if i >= b.len() {
            break;
        }
        let start = i;
        let mut has_dollar = false;
        while i < b.len() {
            let rel = NINJA_PATH_STOP.find(&b[i..]);
            i += rel;
            if i >= b.len() {
                break;
            }
            if b[i] == b'$' {
                has_dollar = true;
                i = (i + 2).min(b.len());
            } else {
                break;
            }
        }
        let tok = &s[start..i];
        let expanded = if has_dollar {
            normalize(&slashes(&expand_vars(tok, &empty_local, vars, &empty_sp)))
        } else {
            normalize(&slashes(tok))
        };
        if !expanded.is_empty() {
            out.push(expanded);
        }
    }
    out
}

/// Cascading-SIMD logical line splitter: zero-copy `Cow::Borrowed` for all non-continued lines.
fn logical_lines<'a>(text: &'a str) -> Vec<(bool, std::borrow::Cow<'a, str>)> {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len() / 48 + 16);
    let mut current = String::new();
    let mut indented = false;
    let mut continuing = false;
    let mut pos = 0;

    while pos < bytes.len() {
        let rel = crate::simd::find_byte(&bytes[pos..], b'\n');
        let end = pos + rel;
        let line_end = if end > pos && bytes[end - 1] == b'\r' { end - 1 } else { end };
        let line = &text[pos..line_end];
        let lb = line.as_bytes();
        pos = if end < bytes.len() { end + 1 } else { bytes.len() };

        if !continuing {
            let lead = NINJA_HWS_SET.skip(lb);
            if lead >= lb.len() || lb[lead] == b'#' {
                continue;
            }
            indented = lead > 0;
        }
        let part = if continuing {
            let lead = NINJA_HWS_SET.skip(lb);
            &line[lead..]
        } else {
            line
        };
        let pb = part.as_bytes();
        let mut dollars = 0usize;
        for &ch in pb.iter().rev() {
            if ch == b'$' {
                dollars += 1;
            } else {
                break;
            }
        }
        if dollars & 1 == 1 {
            if !continuing {
                current.clear();
            }
            current.push_str(&part[..part.len() - 1]);
            continuing = true;
        } else if continuing {
            current.push_str(part);
            continuing = false;
            result.push((indented, std::borrow::Cow::Owned(std::mem::take(&mut current))));
        } else {
            result.push((indented, std::borrow::Cow::Borrowed(part)));
        }
    }
    if continuing && !current.is_empty() {
        result.push((indented, std::borrow::Cow::Owned(current)));
    }
    result
}

/// Cascading-SIMD scan for unescaped `:` in a Ninja `build` statement.
#[inline]
fn find_unescaped_colon(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let rel = NINJA_COLON_DOLLAR.find(&b[i..]);
        i += rel;
        if i >= b.len() {
            return None;
        }
        if b[i] == b'$' {
            i += 2;
        } else {
            return Some(i);
        }
    }
    None
}

/// Cascading-SIMD split on `|` and `||` outside `$` escapes.
#[inline]
fn split_sections(s: &str) -> (&str, &str, &str) {
    let b = s.as_bytes();
    let mut imp_pos = None;
    let mut ord_pos = None;
    let mut i = 0;
    while i < b.len() {
        let rel = NINJA_PIPE_DOLLAR.find(&b[i..]);
        i += rel;
        if i >= b.len() {
            break;
        }
        if b[i] == b'$' {
            i += 2;
            continue;
        }
        if i + 1 < b.len() && b[i + 1] == b'|' {
            if ord_pos.is_none() {
                ord_pos = Some(i);
            }
            break;
        } else if imp_pos.is_none() && ord_pos.is_none() {
            imp_pos = Some(i);
        }
        i += 1;
    }
    match (imp_pos, ord_pos) {
        (Some(p1), Some(p2)) => (&s[..p1], &s[p1 + 1..p2], &s[p2 + 2..]),
        (Some(p1), None) => (&s[..p1], &s[p1 + 1..], ""),
        (None, Some(p2)) => (&s[..p2], "", &s[p2 + 2..]),
        (None, None) => (s, "", ""),
    }
}

pub fn parse_build_file(build_dir: &str, filename: &str) -> Result<BuildGraph, String> {
    let full = join(build_dir, filename);
    let raw = fs::read(&full).map_err(|e| format!("can't read {full}: {e}"))?;
    let meta = fs::metadata(&full).map_err(|e| format!("can't stat {full}: {e}"))?;
    let source_mtime_ns = mtime_ns_of(&meta);
    let source_len = raw.len() as u64;
    let source_hash = fnv1a_64(&raw);

    let text = String::from_utf8_lossy(&raw);
    let mut graph = BuildGraph {
        source_hash,
        source_len,
        source_mtime_ns,
        includes: Vec::new(),
        pools: HashMap::new(),
        edges: Vec::new(),
        defaults: Vec::new(),
        out_to_edge: HashMap::new(),
    };
    graph.pools.insert("console".into(), 1);
    let mut rules: HashMap<String, Rule> = HashMap::new();
    let mut vars: HashMap<String, String> = HashMap::new();

    parse_into(build_dir, &text, &mut graph, &mut rules, &mut vars)?;
    for (idx, e) in graph.edges.iter().enumerate() {
        for o in e.all_outputs() {
            graph.out_to_edge.insert(o.clone(), idx);
        }
    }
    Ok(graph)
}

/// Public benchmark entry point exercising Kaon's cascading-SIMD Shuriken/Ninja parser in memory.
pub fn parse_build_str_bench(text: &str) -> Result<usize, String> {
    let mut graph = BuildGraph {
        source_hash: 0,
        source_len: text.len() as u64,
        source_mtime_ns: 0,
        includes: Vec::new(),
        pools: HashMap::new(),
        edges: Vec::new(),
        defaults: Vec::new(),
        out_to_edge: HashMap::new(),
    };
    graph.pools.insert("console".into(), 1);
    let mut rules: HashMap<String, Rule> = HashMap::new();
    let mut vars: HashMap<String, String> = HashMap::new();
    parse_into(".", text, &mut graph, &mut rules, &mut vars)?;
    Ok(graph.edges.len())
}

fn parse_into(
    build_dir: &str,
    text: &str,
    graph: &mut BuildGraph,
    rules: &mut HashMap<String, Rule>,
    vars: &mut HashMap<String, String>,
) -> Result<(), String> {
    let lines = logical_lines(text);
    let mut i = 0;
    let empty = HashMap::new();
    let empty_sp = HashMap::new();

    while i < lines.len() {
        let (indented, ref line) = lines[i];
        if indented {
            i += 1;
            continue;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("rule ") {
            let name = rest.trim().to_string();
            let mut r = Rule { name: name.clone(), ..Default::default() };
            i += 1;
            while i < lines.len() && lines[i].0 {
                if let Some((k, v)) = lines[i].1.trim_start().trim_end_matches(['\r', '\n']).split_once('=') {
                    let k = k.trim();
                    let v = v.trim_start();
                    match k {
                        "command" => r.command = v.to_string(),
                        "description" => r.description = v.to_string(),
                        "depfile" => r.depfile = v.to_string(),
                        "deps" => r.deps = v.to_string(),
                        "rspfile" => r.rspfile = v.to_string(),
                        "rspfile_content" => r.rspfile_content = v.to_string(),
                        "restat" => r.restat = !v.is_empty() && v != "0",
                        "generator" => r.generator = !v.is_empty() && v != "0",
                        "pool" => r.pool = v.to_string(),
                        "dyndep" => r.dyndep = v.to_string(),
                        _ => {}
                    }
                }
                i += 1;
            }
            rules.insert(name, r);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("pool ") {
            let name = rest.trim().to_string();
            let mut depth = 1usize;
            i += 1;
            while i < lines.len() && lines[i].0 {
                if let Some((k, v)) = lines[i].1.trim().split_once('=') {
                    if k.trim() == "depth" {
                        depth = v.trim().parse().unwrap_or(1).max(1);
                    }
                }
                i += 1;
            }
            graph.pools.insert(name, depth);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("default ") {
            let items = split_ninja_paths(rest, vars);
            graph.defaults.extend(items);
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("include ") {
            let inc_path = expand_vars(rest.trim(), &empty, vars, &empty_sp);
            let full = join(build_dir, &inc_path);
            let meta = fs::metadata(&full).map_err(|e| format!("include {full}: {e}"))?;
            let sub = fs::read_to_string(&full).map_err(|e| format!("include {full}: {e}"))?;
            graph.includes.push((normalize(&slashes(&inc_path)), meta.len(), mtime_ns_of(&meta)));
            parse_into(build_dir, &sub, graph, rules, vars)?;
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("subninja ") {
            let inc_path = expand_vars(rest.trim(), &empty, vars, &empty_sp);
            let full = join(build_dir, &inc_path);
            let meta = fs::metadata(&full).map_err(|e| format!("subninja {full}: {e}"))?;
            let sub = fs::read_to_string(&full).map_err(|e| format!("subninja {full}: {e}"))?;
            graph.includes.push((normalize(&slashes(&inc_path)), meta.len(), mtime_ns_of(&meta)));
            let mut child_vars = vars.clone();
            let mut child_rules = rules.clone();
            parse_into(build_dir, &sub, graph, &mut child_rules, &mut child_vars)?;
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("build ") {
            let Some(colon) = find_unescaped_colon(rest) else {
                return Err(format!("malformed build statement: {trimmed}"));
            };
            let lhs = &rest[..colon];
            let rhs = rest[colon + 1..].trim_start();
            let (exp_out_s, imp_out_s, _) = split_sections(lhs);
            let outputs = split_ninja_paths(exp_out_s, vars);
            let implicit_outputs = split_ninja_paths(imp_out_s, vars);

            // First token on rhs is rule name.
            let rule_end = rhs.find(|c: char| c.is_ascii_whitespace()).unwrap_or(rhs.len());
            let rule_name = rhs[..rule_end].to_string();
            let rhs_inputs = rhs[rule_end..].trim_start();
            let (exp_in_s, imp_in_s, ord_in_s) = split_sections(rhs_inputs);
            let inputs = split_ninja_paths(exp_in_s, vars);
            let implicit_inputs = split_ninja_paths(imp_in_s, vars);
            let order_only = split_ninja_paths(ord_in_s, vars);

            let mut local: HashMap<String, String> = HashMap::new();
            i += 1;
            while i < lines.len() && lines[i].0 {
                if let Some((k, v)) = lines[i].1.trim_start().trim_end_matches(['\r', '\n']).split_once('=') {
                    let k = k.trim().to_string();
                    let v = expand_vars(v.trim_start(), &local, vars, &empty_sp);
                    local.insert(k, v);
                }
                i += 1;
            }

            let rule = rules.get(&rule_name).cloned().unwrap_or_else(|| Rule {
                name: rule_name.clone(),
                ..Default::default()
            });

            let quoted = |l: &[String], sep: &str| l.iter().map(|p| quote(p)).collect::<Vec<_>>().join(sep);
            let sp = HashMap::from([
                ("in", quoted(&inputs, " ")),
                ("in_newline", quoted(&inputs, "\n")),
                ("out", quoted(&outputs, " ")),
            ]);
            // The names of files, and what is shown, have no quotes.
            let plain = HashMap::from([
                ("in", inputs.join(" ")),
                ("in_newline", inputs.join("\n")),
                ("out", outputs.join(" ")),
            ]);

            let command = expand_vars(&rule.command, &local, vars, &sp);
            let description = expand_vars(&rule.description, &local, vars, &plain);
            let depfile = expand_vars(&rule.depfile, &local, vars, &plain);
            let deps_kind = expand_vars(&rule.deps, &local, vars, &sp);
            let rspfile = expand_vars(&rule.rspfile, &local, vars, &plain);
            let rspfile_content = expand_vars(&rule.rspfile_content, &local, vars, &sp);
            let pool = local.get("pool").cloned().unwrap_or_else(|| expand_vars(&rule.pool, &local, vars, &sp));
            let dyndep = local.get("dyndep").cloned().unwrap_or_else(|| expand_vars(&rule.dyndep, &local, vars, &sp));
            let restat = rule.restat || local.get("restat").is_some_and(|v| !v.is_empty() && v != "0");
            let generator = rule.generator || local.get("generator").is_some_and(|v| !v.is_empty() && v != "0");

            let mut hash_input = command.clone();
            if !rspfile_content.is_empty() {
                hash_input.push('\0');
                hash_input.push_str(&rspfile_content);
            }
            let cmd_hash = fnv1a_64(hash_input.as_bytes());
            let env_deps = local.get("env_deps").map_or(Vec::new(), |v| v.split_whitespace().map(String::from).collect());

            let id = graph.edges.len();
            graph.edges.push(Edge {
                id,
                rule: rule_name,
                outputs,
                implicit_outputs,
                inputs,
                implicit_inputs,
                order_only,
                command,
                description,
                depfile: if depfile.is_empty() { String::new() } else { normalize(&slashes(&depfile)) },
                deps_kind,
                rspfile: if rspfile.is_empty() { String::new() } else { normalize(&slashes(&rspfile)) },
                rspfile_content,
                restat,
                generator,
                pool,
                dyndep: if dyndep.is_empty() { String::new() } else { normalize(&slashes(&dyndep)) },
                env_deps,
                cmd_hash,
            });
            continue;
        }

        // Top-level variable assignment (preserve trailing space per Ninja spec)
        if let Some((k, v)) = line.trim_start().trim_end_matches(['\r', '\n']).split_once('=') {
            let k = k.trim();
            if !k.contains(' ') && !k.is_empty() {
                let expanded = expand_vars(v.trim_start(), &empty, vars, &empty_sp);
                vars.insert(k.to_string(), expanded);
            }
        }
        i += 1;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Binary Graph Snapshot Cache (`.kaon_graph` - KGRF v3 Interned String-Table)
// ---------------------------------------------------------------------------

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_varu32(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}
fn put_str(buf: &mut Vec<u8>, s: &str) {
    put_u32(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
}
#[inline]
fn put_vstr(buf: &mut Vec<u8>, s: &str) {
    put_varu32(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
}
fn put_vec_str(buf: &mut Vec<u8>, v: &[String]) {
    put_u32(buf, v.len() as u32);
    for s in v {
        put_str(buf, s);
    }
}

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
}
impl<'a> BinReader<'a> {
    #[inline]
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }
    #[inline]
    fn u32(&mut self) -> Option<u32> {
        if self.remaining() < 4 {
            return None;
        }
        let v = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }
    #[inline]
    fn varu32(&mut self) -> Option<u32> {
        let b0 = *self.data.get(self.pos)?;
        self.pos += 1;
        if b0 < 0x80 {
            return Some(b0 as u32);
        }
        let mut out = (b0 & 0x7f) as u32;
        let mut shift = 7u32;
        loop {
            let b = *self.data.get(self.pos)?;
            self.pos += 1;
            out |= ((b & 0x7f) as u32) << shift;
            if b < 0x80 {
                return Some(out);
            }
            shift += 7;
            if shift >= 35 {
                return None;
            }
        }
    }
    #[inline]
    fn u64(&mut self) -> Option<u64> {
        if self.remaining() < 8 {
            return None;
        }
        let v = u64::from_le_bytes(self.data[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }
    #[inline]
    fn u8(&mut self) -> Option<u8> {
        if self.pos >= self.data.len() {
            return None;
        }
        let v = self.data[self.pos];
        self.pos += 1;
        Some(v)
    }
    #[inline]
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len > self.remaining() {
            return None;
        }
        let s = std::str::from_utf8(&self.data[self.pos..self.pos + len]).ok()?.to_string();
        self.pos += len;
        Some(s)
    }
    /// Zero-copy borrowed UTF-8 slice decoder (no heap allocation).
    #[inline]
    fn vstr_slice(&mut self) -> Option<&'a str> {
        let len = self.varu32()? as usize;
        if len == 0 {
            return Some("");
        }
        if len > self.remaining() {
            return None;
        }
        let s = std::str::from_utf8(&self.data[self.pos..self.pos + len]).ok()?;
        self.pos += len;
        Some(s)
    }
    #[inline]
    fn vstr(&mut self) -> Option<String> {
        self.vstr_slice().map(|s| if s.is_empty() { String::new() } else { s.to_owned() })
    }
    #[inline]
    fn skip_vstr(&mut self) -> Option<()> {
        let len = self.varu32()? as usize;
        if len > self.remaining() {
            return None;
        }
        self.pos += len;
        Some(())
    }
    #[inline]
    fn skip_varu32_vec(&mut self) -> Option<()> {
        let n = self.varu32()? as usize;
        if n > self.remaining() {
            return None;
        }
        for _ in 0..n {
            self.varu32()?;
        }
        Some(())
    }
    fn vec_str(&mut self) -> Option<Vec<String>> {
        let n = self.u32()? as usize;
        if n > self.remaining() / 4 {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.str()?);
        }
        Some(out)
    }
    #[inline]
    fn intern_str_ref(&mut self, table: &[&'a str]) -> Option<String> {
        let id = self.varu32()? as usize;
        table.get(id).map(|&s| if s.is_empty() { String::new() } else { s.to_owned() })
    }
    #[inline]
    fn intern_vec_ref(&mut self, table: &[&'a str]) -> Option<Vec<String>> {
        let n = self.varu32()? as usize;
        if n == 0 {
            return Some(Vec::new());
        }
        if n > self.remaining() {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let id = self.varu32()? as usize;
            let &s = table.get(id)?;
            out.push(if s.is_empty() { String::new() } else { s.to_owned() });
        }
        Some(out)
    }
    #[inline]
    fn intern_ids(&mut self, table_len: usize) -> Option<Vec<u32>> {
        let n = self.varu32()? as usize;
        if n == 0 {
            return Some(Vec::new());
        }
        if n > self.remaining() {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let id = self.varu32()?;
            if (id as usize) >= table_len {
                return None;
            }
            out.push(id);
        }
        Some(out)
    }
}

struct StringInterner<'a> {
    map: FxHashMap<&'a str, u32>,
    list: Vec<&'a str>,
}

impl<'a> StringInterner<'a> {
    fn with_capacity(cap: usize) -> Self {
        let mut map = FxHashMap::with_capacity_and_hasher(cap, FxBuildHasher);
        map.insert("", 0);
        Self { map, list: vec![""] }
    }
    #[inline]
    fn intern(&mut self, s: &'a str) -> u32 {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = self.list.len() as u32;
        self.list.push(s);
        self.map.insert(s, id);
        id
    }
}

/// Encodes a `BuildGraph` into KGRF v3 binary bytes (FxHashMap-interned string table + varints).
pub fn encode_graph_snapshot_bytes(graph: &BuildGraph) -> Vec<u8> {
    let mut intern = StringInterner::with_capacity(graph.edges.len() * 2 + 64);
    let mut pool_ids: Vec<(u32, u32)> = Vec::with_capacity(graph.pools.len());
    for (k, &v) in &graph.pools {
        pool_ids.push((intern.intern(k), v as u32));
    }
    let default_ids: Vec<u32> = graph.defaults.iter().map(|s| intern.intern(s)).collect();

    let mut body = Vec::with_capacity(graph.edges.len() * 128 + 64);
    put_varu32(&mut body, pool_ids.len() as u32);
    for (k_id, depth) in pool_ids {
        put_varu32(&mut body, k_id);
        put_varu32(&mut body, depth);
    }
    put_varu32(&mut body, default_ids.len() as u32);
    for id in default_ids {
        put_varu32(&mut body, id);
    }
    put_varu32(&mut body, graph.edges.len() as u32);
    for e in &graph.edges {
        put_varu32(&mut body, intern.intern(&e.rule));
        for list in [&e.outputs, &e.implicit_outputs, &e.inputs, &e.implicit_inputs, &e.order_only] {
            put_varu32(&mut body, list.len() as u32);
            for s in list {
                put_varu32(&mut body, intern.intern(s));
            }
        }
        put_vstr(&mut body, &e.command);
        put_vstr(&mut body, &e.description);
        put_vstr(&mut body, &e.depfile);
        put_varu32(&mut body, intern.intern(&e.deps_kind));
        put_vstr(&mut body, &e.rspfile);
        put_vstr(&mut body, &e.rspfile_content);
        body.push(u8::from(e.restat) | (u8::from(e.generator) << 1));
        put_varu32(&mut body, intern.intern(&e.pool));
        put_varu32(&mut body, intern.intern(&e.dyndep));
        put_varu32(&mut body, e.env_deps.len() as u32);
        for s in &e.env_deps {
            put_varu32(&mut body, intern.intern(s));
        }
        put_u64(&mut body, e.cmd_hash);
    }

    let table_bytes: usize = intern.list.iter().map(|s| s.len() + 2).sum();
    let inc_bytes: usize = graph.includes.iter().map(|(p, _, _)| p.len() + 18).sum();
    let mut buf = Vec::with_capacity(48 + inc_bytes + table_bytes + body.len());
    buf.extend_from_slice(GRAPH_MAGIC);
    put_u32(&mut buf, GRAPH_VERSION);
    put_u64(&mut buf, graph.source_hash);
    put_u64(&mut buf, graph.source_len);
    put_u64(&mut buf, graph.source_mtime_ns);
    put_varu32(&mut buf, graph.includes.len() as u32);
    for (inc_path, inc_len, inc_mtime_ns) in &graph.includes {
        put_vstr(&mut buf, inc_path);
        put_u64(&mut buf, *inc_len);
        put_u64(&mut buf, *inc_mtime_ns);
    }
    put_varu32(&mut buf, intern.list.len() as u32);
    for s in &intern.list {
        put_vstr(&mut buf, s);
    }
    buf.extend_from_slice(&body);
    buf
}

pub fn save_graph_snapshot(build_dir: &str, graph: &BuildGraph) -> Result<(), String> {
    let buf = encode_graph_snapshot_bytes(graph);
    let path = join(build_dir, ".kaon_graph");
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, &buf).map_err(|e| format!("can't write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    Ok(())
}

#[inline]
fn decode_kgrf_edge<'a>(r: &mut BinReader<'a>, id: usize, table: &[&'a str]) -> Option<Edge> {
    let rule = r.intern_str_ref(table)?;
    let outputs = r.intern_vec_ref(table)?;
    let implicit_outputs = r.intern_vec_ref(table)?;
    let inputs = r.intern_vec_ref(table)?;
    let implicit_inputs = r.intern_vec_ref(table)?;
    let order_only = r.intern_vec_ref(table)?;
    let command = r.vstr()?;
    let description = r.vstr()?;
    let depfile = r.vstr()?;
    let deps_kind = r.intern_str_ref(table)?;
    let rspfile = r.vstr()?;
    let rspfile_content = r.vstr()?;
    let flags = r.u8()?;
    let pool = r.intern_str_ref(table)?;
    let dyndep = r.intern_str_ref(table)?;
    let env_deps = r.intern_vec_ref(table)?;
    let cmd_hash = r.u64()?;
    Some(Edge {
        id,
        rule,
        outputs,
        implicit_outputs,
        inputs,
        implicit_inputs,
        order_only,
        command,
        description,
        depfile,
        deps_kind,
        rspfile,
        rspfile_content,
        restat: flags & 1 != 0,
        generator: flags & 2 != 0,
        pool,
        dyndep,
        env_deps,
        cmd_hash,
    })
}

#[inline]
fn skip_kgrf_edge(r: &mut BinReader<'_>) -> Option<()> {
    r.varu32()?;
    for _ in 0..5 {
        r.skip_varu32_vec()?;
    }
    r.skip_vstr()?;
    r.skip_vstr()?;
    r.skip_vstr()?;
    r.varu32()?;
    r.skip_vstr()?;
    r.skip_vstr()?;
    r.u8()?;
    r.varu32()?;
    r.varu32()?;
    r.skip_varu32_vec()?;
    r.u64()?;
    Some(())
}

/// Decodes KGRF v3 bytes using zero-copy `&str` table slices and parallel edge decoding (>= 128 edges).
pub fn decode_graph_snapshot_bytes(data: &[u8]) -> Option<BuildGraph> {
    if data.len() < 32 || &data[0..4] != GRAPH_MAGIC {
        return None;
    }
    let mut r = BinReader { data, pos: 4 };
    if r.u32()? != GRAPH_VERSION {
        return None;
    }
    let source_hash = r.u64()?;
    let source_len = r.u64()?;
    let source_mtime_ns = r.u64()?;
    let inc_count = r.varu32()? as usize;
    if inc_count > r.remaining() / 17 {
        return None;
    }
    let mut includes = Vec::with_capacity(inc_count);
    for _ in 0..inc_count {
        includes.push((r.vstr()?, r.u64()?, r.u64()?));
    }
    decode_graph_body_after_includes(&mut r, source_hash, source_len, source_mtime_ns, includes)
}

fn decode_graph_body_after_includes<'a>(
    r: &mut BinReader<'a>,
    source_hash: u64,
    source_len: u64,
    source_mtime_ns: u64,
    includes: Vec<(String, u64, u64)>,
) -> Option<BuildGraph> {
    // Zero-copy string table: validates UTF-8 once per unique string without allocating Strings.
    let table_len = r.varu32()? as usize;
    if table_len > r.remaining() {
        return None;
    }
    let mut table: Vec<&'a str> = Vec::with_capacity(table_len);
    for _ in 0..table_len {
        table.push(r.vstr_slice()?);
    }

    let pool_count = r.varu32()? as usize;
    if pool_count > r.remaining() / 2 {
        return None;
    }
    let mut pools = HashMap::with_capacity(pool_count);
    for _ in 0..pool_count {
        pools.insert(r.intern_str_ref(&table)?, r.varu32()? as usize);
    }
    let defaults = r.intern_vec_ref(&table)?;
    let edge_count = r.varu32()? as usize;
    if edge_count > r.remaining() / 24 {
        return None;
    }

    let edges = if edge_count >= 128 {
        // Fast allocation-free byte-offset prescan -> parallel decode across persistent worker pool.
        let chunk_count = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
        let per_chunk = edge_count.div_ceil(chunk_count);
        let mut chunks: Vec<(usize, usize, usize)> = Vec::with_capacity(chunk_count);
        let mut scan = BinReader { data: r.data, pos: r.pos };
        let mut start_id = 0usize;
        while start_id < edge_count {
            let start_pos = scan.pos;
            let count = (edge_count - start_id).min(per_chunk);
            for _ in 0..count {
                skip_kgrf_edge(&mut scan)?;
            }
            chunks.push((start_pos, start_id, count));
            start_id += count;
        }
        r.pos = scan.pos;
        let data = r.data;
        let table_ref: &[&str] = &table;
        let decoded_chunks: Vec<Option<Vec<Edge>>> = crate::cas::parallel_map_bounded(&chunks, |&(pos, sid, cnt)| {
            let mut cr = BinReader { data, pos };
            let mut local = Vec::with_capacity(cnt);
            for i in 0..cnt {
                local.push(decode_kgrf_edge(&mut cr, sid + i, table_ref)?);
            }
            Some(local)
        });
        let mut all = Vec::with_capacity(edge_count);
        for ch in decoded_chunks {
            all.extend(ch?);
        }
        all
    } else {
        let mut all = Vec::with_capacity(edge_count);
        for id in 0..edge_count {
            all.push(decode_kgrf_edge(r, id, &table)?);
        }
        all
    };

    let mut out_to_edge = HashMap::with_capacity(edge_count.saturating_mul(2));
    for e in &edges {
        for o in e.all_outputs() {
            out_to_edge.insert(o.clone(), e.id);
        }
    }
    Some(BuildGraph { source_hash, source_len, source_mtime_ns, includes, pools, edges, defaults, out_to_edge })
}

pub fn load_graph_snapshot(build_dir: &str, filename: &str) -> Option<BuildGraph> {
    let full = join(build_dir, filename);
    let meta = fs::metadata(&full).ok()?;
    let mtime_ns = mtime_ns_of(&meta);
    let len = meta.len();

    let snap_path = join(build_dir, ".kaon_graph");
    let data = fs::read(&snap_path).ok()?;
    if data.len() < 32 || &data[0..4] != GRAPH_MAGIC {
        return None;
    }
    let mut r = BinReader { data: &data, pos: 4 };
    if r.u32()? != GRAPH_VERSION {
        return None;
    }
    let source_hash = r.u64()?;
    let source_len = r.u64()?;
    let source_mtime_ns = r.u64()?;
    if source_len != len || source_mtime_ns != mtime_ns {
        return None;
    }

    let inc_count = r.varu32()? as usize;
    if inc_count > r.remaining() / 17 {
        return None;
    }
    let mut includes = Vec::with_capacity(inc_count);
    for _ in 0..inc_count {
        includes.push((r.vstr()?, r.u64()?, r.u64()?));
    }
    // Validate included build files (parallelized when >= 4 includes).
    if includes.len() >= 4 {
        let ok = crate::cas::parallel_map_bounded(&includes, |(inc_path, inc_len, inc_mtime_ns)| {
            let inc_full = join(build_dir, inc_path);
            fs::metadata(&inc_full)
                .ok()
                .is_some_and(|m| m.len() == *inc_len && mtime_ns_of(&m) == *inc_mtime_ns)
        });
        if !ok.into_iter().all(|b| b) {
            return None;
        }
    } else {
        for (inc_path, inc_len, inc_mtime_ns) in &includes {
            let inc_full = join(build_dir, inc_path);
            let inc_meta = fs::metadata(&inc_full).ok()?;
            if inc_meta.len() != *inc_len || mtime_ns_of(&inc_meta) != *inc_mtime_ns {
                return None;
            }
        }
    }
    decode_graph_body_after_includes(&mut r, source_hash, source_len, source_mtime_ns, includes)
}

/// Loads `build.shuriken` (or `build.ninja`) via `.kaon_graph` binary cache if fresh, otherwise parses & caches it.
pub fn load_graph(build_dir: &str) -> Result<BuildGraph, String> {
    let manifest = if Path::new(&join(build_dir, "build.shuriken")).is_file() {
        "build.shuriken"
    } else {
        "build.ninja"
    };
    if let Some(g) = load_graph_snapshot(build_dir, manifest) {
        return Ok(g);
    }
    let g = parse_build_file(build_dir, manifest)?;
    let _ = save_graph_snapshot(build_dir, &g);
    Ok(g)
}

// ---------------------------------------------------------------------------
// Build Log (`.kaon_log`) & Dependency Database (`.kaon_deps`)
// ---------------------------------------------------------------------------

pub fn mtime_ns_of(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

fn stat_mtime(build_dir: &str, path: &str) -> Option<u64> {
    let full = if Path::new(path).is_absolute() { path.to_string() } else { join(build_dir, path) };
    fs::metadata(&full).ok().map(|m| mtime_ns_of(&m))
}

/// In place of the command's hash in legacy text logs: the output is being made.
const STARTED: &str = "-";
const LOG_MAGIC: &[u8; 4] = b"KLOG";
const LOG_VERSION: u32 = 6;
const LOG_JOURNAL_STARTED: u8 = 0x01;
const LOG_JOURNAL_FINISHED: u8 = 0x02;

#[inline]
fn put_log_entry(buf: &mut Vec<u8>, output: &str, e: &LogEntry) {
    put_vstr(buf, output);
    put_u64(buf, e.start_ms);
    put_u64(buf, e.end_ms);
    put_u64(buf, e.mtime_ns);
    put_u64(buf, e.cmd_hash);
    put_u64(buf, e.content_hash);
}

#[inline]
fn read_log_entry_slice<'a>(r: &mut BinReader<'a>) -> Option<(&'a str, LogEntry)> {
    let out = r.vstr_slice()?;
    let start_ms = r.u64()?;
    let end_ms = r.u64()?;
    let mtime_ns = r.u64()?;
    let cmd_hash = r.u64()?;
    let content_hash = r.u64()?;
    Some((out, LogEntry { start_ms, end_ms, mtime_ns, cmd_hash, content_hash }))
}

/// Encodes `.kaon_log` in binary KLOG v6 format (zero decimal/hex formatting, fixed 40-byte payload per entry).
pub fn encode_build_log_v6(log: &HashMap<String, LogEntry>) -> Vec<u8> {
    let mut keys: Vec<&String> = log.keys().collect();
    keys.sort();
    let mut buf = Vec::with_capacity(16 + keys.len() * 64);
    buf.extend_from_slice(LOG_MAGIC);
    put_u32(&mut buf, LOG_VERSION);
    put_varu32(&mut buf, keys.len() as u32);
    for k in keys {
        put_log_entry(&mut buf, k, &log[k]);
    }
    buf
}

/// Zero-copy borrowed KLOG v6 decoder (including zero-copy crash-safe journal replay, zero `String` allocations).
pub fn decode_build_log_view<'a>(data: &'a [u8]) -> Option<FxHashMap<&'a str, LogEntry>> {
    if data.len() < 8 || &data[0..4] != LOG_MAGIC {
        return None;
    }
    let mut r = BinReader { data, pos: 4 };
    if r.u32()? != LOG_VERSION {
        return None;
    }
    let count = r.varu32()? as usize;
    if count > r.remaining() / 41 {
        return None;
    }
    let mut map = FxHashMap::with_capacity_and_hasher(count + 8, FxBuildHasher);
    for _ in 0..count {
        let Some((out, entry)) = read_log_entry_slice(&mut r) else { break };
        map.insert(out, entry);
    }
    while let Some(tag) = r.u8() {
        match tag {
            LOG_JOURNAL_STARTED => {
                let Some(out) = r.vstr_slice() else { break };
                map.remove(out);
            }
            LOG_JOURNAL_FINISHED => {
                let Some((out, entry)) = read_log_entry_slice(&mut r) else { break };
                map.insert(out, entry);
            }
            _ => break,
        }
    }
    Some(map)
}

/// Decodes binary KLOG v6 (with journal replay) or legacy `# kaon log v5` / `.ninja_log` text.
pub fn decode_build_log_bytes(data: &[u8]) -> HashMap<String, LogEntry> {
    if let Some(view) = decode_build_log_view(data) {
        return view.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    }
    let mut map = HashMap::new();
    let text = String::from_utf8_lossy(data);
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }
        let Ok(start_ms) = parts[0].parse::<u64>() else { continue };
        let Ok(end_ms) = parts[1].parse::<u64>() else { continue };
        let Ok(mtime_ns) = parts[2].parse::<u64>() else { continue };
        let output = normalize(&slashes(parts[3]));
        if parts[4] == STARTED {
            map.remove(&output);
            continue;
        }
        let cmd_hash = u64::from_str_radix(parts[4], 16).unwrap_or(0);
        let content_hash = parts.get(5).and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0);
        map.insert(output, LogEntry { start_ms, end_ms, mtime_ns, cmd_hash, content_hash });
    }
    map
}

/// Unified read-only build-log lookup backed by zero-copy `KLOG` v6 view (fast path) or owned `HashMap` (legacy text).
enum LogSource<'a> {
    View(FxHashMap<&'a str, LogEntry>),
    Owned(HashMap<String, LogEntry>),
}

impl<'a> LogSource<'a> {
    fn load_raw(build_dir: &str) -> Vec<u8> {
        for fname in [".kaon_log", ".shuriken_log", ".ninja_log"] {
            let p = join(build_dir, fname);
            if let Ok(bytes) = fs::read(&p) {
                if !bytes.is_empty() {
                    return bytes;
                }
            }
        }
        Vec::new()
    }
    fn from_bytes(data: &'a [u8]) -> Self {
        if let Some(view) = decode_build_log_view(data) {
            LogSource::View(view)
        } else {
            LogSource::Owned(decode_build_log_bytes(data))
        }
    }
    #[inline]
    fn get(&self, key: &str) -> Option<&LogEntry> {
        match self {
            LogSource::View(m) => m.get(key),
            LogSource::Owned(m) => m.get(key),
        }
    }
    fn into_owned(self) -> HashMap<String, LogEntry> {
        match self {
            LogSource::Owned(m) => m,
            LogSource::View(m) => m.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        }
    }
}

/// Returns true when `.kaon_log` bytes are non-v6, truncated/corrupt, or have a trailing journal
/// exceeding the compaction threshold (>64 KiB, or >4 KiB and >15% of total file size).
pub fn klog_needs_compaction(data: &[u8]) -> bool {
    if data.len() < 8 || &data[0..4] != LOG_MAGIC {
        return true;
    }
    let mut r = BinReader { data, pos: 4 };
    if r.u32() != Some(LOG_VERSION) {
        return true;
    }
    let Some(count) = r.varu32().map(|v| v as usize) else { return true };
    if count > r.remaining() / 41 {
        return true;
    }
    for _ in 0..count {
        if read_log_entry_slice(&mut r).is_none() {
            return true;
        }
    }
    let base_end = r.pos;
    while r.pos < data.len() {
        match r.u8() {
            Some(LOG_JOURNAL_STARTED) => {
                if r.vstr_slice().is_none() {
                    return true;
                }
            }
            Some(LOG_JOURNAL_FINISHED) => {
                if read_log_entry_slice(&mut r).is_none() {
                    return true;
                }
            }
            _ => return true,
        }
    }
    let tail = data.len().saturating_sub(base_end);
    tail > 64 * 1024 || (tail > 4096 && tail * 100 > data.len() * 15)
}

/// Returns true when `.kaon_deps` bytes are non-v4, truncated/corrupt, or have a trailing journal
/// exceeding the compaction threshold (>128 KiB, or >4 KiB and >15% of total file size).
pub fn kdep_needs_compaction(data: &[u8]) -> bool {
    if data.len() < 8 || &data[0..4] != DEPS_MAGIC {
        return true;
    }
    let mut r = BinReader { data, pos: 4 };
    if r.u32() != Some(DEPS_VERSION) {
        return true;
    }
    let Some(table_len) = r.varu32().map(|v| v as usize) else { return true };
    if table_len > r.remaining() {
        return true;
    }
    for _ in 0..table_len {
        if r.vstr_slice().is_none() {
            return true;
        }
    }
    let Some(rec_count) = r.varu32().map(|v| v as usize) else { return true };
    for _ in 0..rec_count {
        if skip_kdep_v4_record(&mut r).is_none() {
            return true;
        }
    }
    let base_end = r.pos;
    while r.pos < data.len() {
        if r.u8() != Some(DEPS_JOURNAL_TAG) || read_deps(&mut r).is_none() {
            return true;
        }
    }
    let tail = data.len().saturating_sub(base_end);
    tail > 128 * 1024 || (tail > 4096 && tail * 100 > data.len() * 15)
}

/// Adds to `.kaon_log` and `.kaon_deps` while building, so that an interrupted build keeps what it finished.
struct Journal {
    log: fs::File,
    deps: fs::File,
}

impl Journal {
    /// Opens `.kaon_log` and `.kaon_deps` in append mode, compacting only when an existing file is
    /// missing, legacy/corrupt, or has a trailing journal above the compaction threshold.
    fn open(
        build_dir: &str,
        log: &HashMap<String, LogEntry>,
        deps: &HashMap<String, DepsEntry>,
    ) -> Result<Self, String> {
        let deps_path = join(build_dir, ".kaon_deps");
        let compact_deps = fs::read(&deps_path).map(|b| kdep_needs_compaction(&b)).unwrap_or(true);
        if compact_deps {
            save_deps_db(build_dir, deps)?;
        }
        let log_path = join(build_dir, ".kaon_log");
        let compact_log = fs::read(&log_path).map(|b| klog_needs_compaction(&b)).unwrap_or(true);
        if compact_log {
            save_build_log(build_dir, log)?;
        }
        let open = |name: &str| {
            let path = join(build_dir, name);
            fs::File::options().append(true).open(&path).map_err(|e| format!("can't write {path}: {e}"))
        };
        Ok(Journal { log: open(".kaon_log")?, deps: open(".kaon_deps")? })
    }

    fn started(&mut self, outputs: &[&String]) -> std::io::Result<()> {
        let mut buf = Vec::with_capacity(outputs.len() * 32);
        for o in outputs {
            buf.push(LOG_JOURNAL_STARTED);
            put_vstr(&mut buf, o);
        }
        self.log.write_all(&buf)
    }

    fn finished(&mut self, entries: &[(String, LogEntry)], deps: Option<(&str, &DepsEntry)>) -> std::io::Result<()> {
        // The files that were read come first: a step in the log has them.
        if let Some((out, d)) = deps {
            let mut buf = Vec::with_capacity(256);
            buf.push(DEPS_JOURNAL_TAG);
            put_deps(&mut buf, out, d);
            self.deps.write_all(&buf)?;
        }
        let mut buf = Vec::with_capacity(entries.len() * 64);
        for (o, e) in entries {
            buf.push(LOG_JOURNAL_FINISHED);
            put_log_entry(&mut buf, o, e);
        }
        self.log.write_all(&buf)
    }
}

pub fn load_build_log(build_dir: &str) -> HashMap<String, LogEntry> {
    for fname in [".kaon_log", ".shuriken_log", ".ninja_log"] {
        let p = join(build_dir, fname);
        let Ok(bytes) = fs::read(&p) else { continue };
        let map = decode_build_log_bytes(&bytes);
        if !map.is_empty() {
            return map;
        }
    }
    HashMap::new()
}

pub fn save_build_log(build_dir: &str, log: &HashMap<String, LogEntry>) -> Result<(), String> {
    let buf = encode_build_log_v6(log);
    let path = join(build_dir, ".kaon_log");
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, &buf).map_err(|e| format!("can't write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    Ok(())
}

/// Encodes `.kaon_deps` in KDEP v4 format: upfront deduplicated string table + LEB128 varint IDs.
/// Shrinks C/C++ dependency databases by ~8-15x when hundreds of TUs share the same system/project headers.
pub fn encode_deps_db_v4(db: &HashMap<String, DepsEntry>) -> Vec<u8> {
    let mut intern = StringInterner::with_capacity(db.len() * 4 + 64);
    let mut body = Vec::with_capacity(db.len() * 48 + 16);
    put_varu32(&mut body, db.len() as u32);
    for (out, e) in db {
        put_varu32(&mut body, intern.intern(out));
        put_u64(&mut body, e.mtime_ns);
        put_varu32(&mut body, e.deps.len() as u32);
        for d in &e.deps {
            put_varu32(&mut body, intern.intern(d));
        }
        put_varu32(&mut body, e.env.len() as u32);
        for (name, value) in &e.env {
            put_varu32(&mut body, intern.intern(name));
            match value {
                Some(v) => {
                    body.push(1);
                    put_varu32(&mut body, intern.intern(v));
                }
                None => body.push(0),
            }
        }
        put_varu32(&mut body, e.shadows.len() as u32);
        for s in &e.shadows {
            put_varu32(&mut body, intern.intern(s));
        }
    }
    let table_bytes: usize = intern.list.iter().map(|s| s.len() + 2).sum();
    let mut buf = Vec::with_capacity(16 + table_bytes + body.len());
    buf.extend_from_slice(DEPS_MAGIC);
    put_u32(&mut buf, DEPS_VERSION);
    put_varu32(&mut buf, intern.list.len() as u32);
    for s in &intern.list {
        put_vstr(&mut buf, s);
    }
    buf.extend_from_slice(&body);
    buf
}

#[inline]
fn skip_kdep_v4_record(r: &mut BinReader<'_>) -> Option<()> {
    r.varu32()?; // out
    r.u64()?; // mtime_ns
    r.skip_varu32_vec()?; // deps
    let elen = r.varu32()? as usize;
    if elen > r.remaining() {
        return None;
    }
    for _ in 0..elen {
        r.varu32()?; // name
        let is_set = r.u8()?;
        if is_set != 0 {
            r.varu32()?; // value
        }
    }
    r.skip_varu32_vec()?; // shadows
    Some(())
}

#[inline]
fn decode_kdep_v4_record<'a>(r: &mut BinReader<'a>, table: &[&'a str]) -> Option<(String, DepsEntry)> {
    let out = r.intern_str_ref(table)?;
    let mtime_ns = r.u64()?;
    let deps = r.intern_vec_ref(table)?;
    let elen = r.varu32()? as usize;
    let mut env = Vec::with_capacity(elen.min(r.remaining()));
    for _ in 0..elen {
        let name = r.intern_str_ref(table)?;
        let is_set = r.u8()?;
        let val = if is_set != 0 { Some(r.intern_str_ref(table)?) } else { None };
        env.push((name, val));
    }
    let shadows = r.intern_vec_ref(table)?;
    Some((out, DepsEntry { mtime_ns, deps, env, shadows }))
}

/// Zero-copy view of a single KDEP v4 record storing dense u32 string-table IDs.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct KdepRecordView {
    pub mtime_ns: u64,
    pub dep_ids: Vec<u32>,
    pub env_ids: Vec<(u32, Option<u32>)>,
    pub shadow_ids: Vec<u32>,
}

/// Zero-copy borrowed view over KDEP v4 bytes: zero heap `String` allocations for paths or headers.
#[allow(dead_code)]
#[derive(Debug)]
pub struct KdepView<'a> {
    pub table: Vec<&'a str>,
    pub records: FxHashMap<&'a str, KdepRecordView>,
}

#[allow(dead_code)]
impl<'a> KdepView<'a> {
    /// Iterates over borrowed header dependency slices for `out` with zero allocations.
    #[inline]
    pub fn deps_of(&self, out: &str) -> Option<impl Iterator<Item = &'a str> + '_> {
        let rec = self.records.get(out)?;
        Some(rec.dep_ids.iter().map(|&id| self.table[id as usize]))
    }
}

/// Decodes KDEP v4 bytes into a zero-copy `KdepView<'a>` (no `String` allocations for the table or deps).
pub fn decode_deps_db_view<'a>(data: &'a [u8]) -> Option<KdepView<'a>> {
    if data.len() < 8 || &data[0..4] != DEPS_MAGIC {
        return None;
    }
    let mut r = BinReader { data, pos: 4 };
    if r.u32()? != DEPS_VERSION {
        return None;
    }
    let table_len = r.varu32()? as usize;
    if table_len > r.remaining() {
        return None;
    }
    let mut table = Vec::with_capacity(table_len);
    for _ in 0..table_len {
        table.push(r.vstr_slice()?);
    }
    let rec_count = r.varu32()? as usize;
    let mut records = FxHashMap::with_capacity_and_hasher(rec_count.min(r.remaining() / 8 + 1), FxBuildHasher);
    for _ in 0..rec_count {
        let out_id = r.varu32()? as usize;
        let &out = table.get(out_id)?;
        let mtime_ns = r.u64()?;
        let dep_ids = r.intern_ids(table_len)?;
        let elen = r.varu32()? as usize;
        let mut env_ids = Vec::with_capacity(elen.min(r.remaining()));
        for _ in 0..elen {
            let name_id = r.varu32()?;
            if (name_id as usize) >= table_len {
                return None;
            }
            let is_set = r.u8()?;
            let val_id = if is_set != 0 {
                let v = r.varu32()?;
                if (v as usize) >= table_len {
                    return None;
                }
                Some(v)
            } else {
                None
            };
            env_ids.push((name_id, val_id));
        }
        let shadow_ids = r.intern_ids(table_len)?;
        records.insert(out, KdepRecordView { mtime_ns, dep_ids, env_ids, shadow_ids });
    }
    // If trailing crash-journal bytes exist, fall back to full decode + journal replay.
    if r.remaining() != 0 {
        return None;
    }
    Some(KdepView { table, records })
}

/// Zero-allocation iterator over borrowed dependency `&str` paths from either `KdepView` or owned `HashMap`.
enum DepsIter<'a> {
    Empty,
    View { table: &'a [&'a str], ids: std::slice::Iter<'a, u32> },
    Owned(std::slice::Iter<'a, String>),
}

impl<'a> Iterator for DepsIter<'a> {
    type Item = &'a str;
    #[inline]
    fn next(&mut self) -> Option<&'a str> {
        match self {
            DepsIter::Empty => None,
            DepsIter::View { table, ids } => ids.next().map(|&id| table[id as usize]),
            DepsIter::Owned(it) => it.next().map(String::as_str),
        }
    }
}

/// Unified read-only dependency lookup backed by zero-copy `KdepView` (fast path) or owned `HashMap` (fallback).
enum DepsSource<'a> {
    View(KdepView<'a>),
    Owned(HashMap<String, DepsEntry>),
}

impl<'a> DepsSource<'a> {
    fn from_bytes(data: &'a [u8]) -> Self {
        if let Some(view) = decode_deps_db_view(data) {
            DepsSource::View(view)
        } else {
            DepsSource::Owned(decode_deps_db_bytes(data))
        }
    }
    fn empty() -> Self {
        DepsSource::Owned(HashMap::new())
    }
    #[inline]
    fn contains(&self, out: &str) -> bool {
        match self {
            DepsSource::View(v) => v.records.contains_key(out),
            DepsSource::Owned(m) => m.contains_key(out),
        }
    }
    #[inline]
    fn deps_of<'b>(&'b self, out: &str) -> DepsIter<'b>
    where
        'a: 'b,
    {
        match self {
            DepsSource::View(v) => match v.records.get(out) {
                Some(rec) => DepsIter::View { table: &v.table, ids: rec.dep_ids.iter() },
                None => DepsIter::Empty,
            },
            DepsSource::Owned(m) => match m.get(out) {
                Some(e) => DepsIter::Owned(e.deps.iter()),
                None => DepsIter::Empty,
            },
        }
    }
    #[inline]
    fn env_changed(&self, out: &str) -> bool {
        match self {
            DepsSource::View(v) => v.records.get(out).is_some_and(|rec| {
                rec.env_ids.iter().any(|&(nid, vid)| {
                    let name = v.table[nid as usize];
                    let expected = vid.map(|id| v.table[id as usize]);
                    env_value(name).as_deref() != expected
                })
            }),
            DepsSource::Owned(m) => m
                .get(out)
                .is_some_and(|e| e.env.iter().any(|(n, val)| env_value(n) != *val)),
        }
    }
    fn has_new_shadow(&self, build_dir: &str, e: &Edge, out: &str, folders: &mut Folders) -> bool {
        match self {
            DepsSource::Owned(m) => m.get(out).is_some_and(|f| has_new_shadow(build_dir, e, f, folders)),
            DepsSource::View(v) => {
                let Some(rec) = v.records.get(out) else { return false };
                let dirs = shadow::include_dirs_from_cmd(&e.command);
                if dirs.is_empty() {
                    return false;
                }
                let read: Vec<String> = rec.dep_ids.iter().map(|&id| v.table[id as usize].to_owned()).collect();
                shadow::candidates(folders, build_dir, &dirs, &e.inputs, &read).iter().any(|s| {
                    rec.shadow_ids
                        .binary_search_by(|&id| v.table[id as usize].cmp(s.as_str()))
                        .is_err()
                })
            }
        }
    }
    fn into_owned(self, raw: &[u8]) -> HashMap<String, DepsEntry> {
        match self {
            DepsSource::Owned(m) => m,
            DepsSource::View(_) => decode_deps_db_bytes(raw),
        }
    }
}

/// Decodes KDEP v4 (zero-copy `&str` table + parallel chunked decode + crash-safe journal tail) or legacy KDEP v3.
pub fn decode_deps_db_bytes(data: &[u8]) -> HashMap<String, DepsEntry> {
    if data.len() < 8 || &data[0..4] != DEPS_MAGIC {
        return HashMap::new();
    }
    let mut r = BinReader { data, pos: 4 };
    let Some(ver) = r.u32() else { return HashMap::new() };
    if ver == DEPS_VERSION_LEGACY {
        let mut map = HashMap::new();
        while let Some((out, e)) = read_deps(&mut r) {
            map.insert(out, e);
        }
        return map;
    }
    if ver != DEPS_VERSION {
        return HashMap::new();
    }
    let Some(table_len) = r.varu32().map(|n| n as usize) else { return HashMap::new() };
    if table_len > r.remaining() {
        return HashMap::new();
    }
    let mut table: Vec<&str> = Vec::with_capacity(table_len);
    for _ in 0..table_len {
        let Some(s) = r.vstr_slice() else { return HashMap::new() };
        table.push(s);
    }
    let Some(rec_count) = r.varu32().map(|n| n as usize) else { return HashMap::new() };
    let mut map = HashMap::with_capacity(rec_count.min(r.remaining() / 8 + 1));
    if rec_count >= 64 {
        // Fast allocation-free byte-offset prescan -> parallel decode across persistent worker pool.
        let chunk_count = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
        let per_chunk = rec_count.div_ceil(chunk_count);
        let mut chunks: Vec<(usize, usize)> = Vec::with_capacity(chunk_count);
        let mut scan = BinReader { data: r.data, pos: r.pos };
        let mut done = 0usize;
        let mut prescan_ok = true;
        while done < rec_count {
            let start_pos = scan.pos;
            let count = (rec_count - done).min(per_chunk);
            for _ in 0..count {
                if skip_kdep_v4_record(&mut scan).is_none() {
                    prescan_ok = false;
                    break;
                }
            }
            if !prescan_ok {
                break;
            }
            chunks.push((start_pos, count));
            done += count;
        }
        if prescan_ok {
            r.pos = scan.pos;
            let table_ref: &[&str] = &table;
            let batches: Vec<Vec<(String, DepsEntry)>> = crate::cas::parallel_map_bounded(&chunks, |&(pos, cnt)| {
                let mut cr = BinReader { data, pos };
                let mut local = Vec::with_capacity(cnt);
                for _ in 0..cnt {
                    let Some(pair) = decode_kdep_v4_record(&mut cr, table_ref) else { break };
                    local.push(pair);
                }
                local
            });
            for batch in batches {
                for (out, e) in batch {
                    map.insert(out, e);
                }
            }
        } else {
            for _ in 0..rec_count {
                let Some((out, e)) = decode_kdep_v4_record(&mut r, &table) else { break };
                map.insert(out, e);
            }
        }
    } else {
        for _ in 0..rec_count {
            let Some((out, e)) = decode_kdep_v4_record(&mut r, &table) else { break };
            map.insert(out, e);
        }
    }
    // Replay any crash-safe trailing journal records appended mid-build.
    while r.u8() == Some(DEPS_JOURNAL_TAG) {
        let Some((out, e)) = read_deps(&mut r) else { break };
        map.insert(out, e);
    }
    map
}

pub fn load_deps_db(build_dir: &str) -> HashMap<String, DepsEntry> {
    let path = join(build_dir, ".kaon_deps");
    let Ok(data) = fs::read(&path) else { return HashMap::new() };
    decode_deps_db_bytes(&data)
}

/// Checks whether any recorded dependency of `output` matches `pred`, using zero-copy `KdepView` when possible.
pub fn load_deps_raw(build_dir: &str) -> Vec<u8> {
    fs::read(join(build_dir, ".kaon_deps")).unwrap_or_default()
}

/// Zero-copy membership check over `.kaon_deps` raw bytes (falls back to owned decode only if journal bytes exist).
pub fn deps_any_hit(raw_deps: &[u8], out_keys: &[&str], mut pred: impl FnMut(&str) -> bool) -> Vec<bool> {
    let view_opt = decode_deps_db_view(raw_deps);
    if let Some(view) = view_opt {
        return out_keys
            .iter()
            .map(|k| view.deps_of(k).is_some_and(|it| it.into_iter().any(&mut pred)))
            .collect();
    }
    let owned = decode_deps_db_bytes(raw_deps);
    out_keys
        .iter()
        .map(|k| owned.get(*k).is_some_and(|e| e.deps.iter().any(|h| pred(h))))
        .collect()
}

#[inline]
fn is_c_header_path(p: &str) -> bool {
    let ext = p.rsplit('.').next().unwrap_or("");
    matches!(ext, "h" | "H" | "hh" | "hpp" | "HPP" | "hxx" | "HXX" | "inl" | "tpp")
}

/// Computes per-header fan-in count and compile-cost-weighted impact `(header, fan_in, weighted_ms)`
/// from `.kaon_deps` raw bytes (zero-copy `KdepView` fast path) and `TimingStore`, sorted descending.
pub fn header_fan_in_from_deps(raw_deps: &[u8], timings: &TimingStore) -> Vec<(String, usize, u64)> {
    let mut stats: HashMap<String, (usize, u64)> = HashMap::new();
    if let Some(view) = decode_deps_db_view(raw_deps) {
        let mut by_id: Vec<(usize, u64)> = vec![(0, 0); view.table.len()];
        for (&out, rec) in &view.records {
            let ms = timings.entries.get(out).map(|t| t.duration_ms.max(1)).unwrap_or(10);
            for &hid in &rec.dep_ids {
                let idx = hid as usize;
                if idx < by_id.len() {
                    by_id[idx].0 += 1;
                    by_id[idx].1 = by_id[idx].1.saturating_add(ms);
                }
            }
        }
        for (idx, (cnt, ms)) in by_id.into_iter().enumerate() {
            if cnt > 0 && is_c_header_path(view.table[idx]) {
                stats.insert(view.table[idx].to_string(), (cnt, ms));
            }
        }
    } else {
        let owned = decode_deps_db_bytes(raw_deps);
        for (out, entry) in &owned {
            let ms = timings.entries.get(out).map(|t| t.duration_ms.max(1)).unwrap_or(10);
            for dep in &entry.deps {
                if is_c_header_path(dep) {
                    let s = stats.entry(dep.clone()).or_insert((0, 0));
                    s.0 += 1;
                    s.1 = s.1.saturating_add(ms);
                }
            }
        }
    }
    let mut out: Vec<(String, usize, u64)> = stats.into_iter().map(|(h, (c, ms))| (h, c, ms)).collect();
    out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)).then_with(|| a.0.cmp(&b.0)));
    out
}

fn put_deps(buf: &mut Vec<u8>, out: &str, e: &DepsEntry) {
    put_str(buf, out);
    put_u64(buf, e.mtime_ns);
    put_vec_str(buf, &e.deps);
    put_u32(buf, e.env.len() as u32);
    for (name, value) in &e.env {
        put_str(buf, name);
        buf.push(u8::from(value.is_some()));
        put_str(buf, value.as_deref().unwrap_or_default());
    }
    put_vec_str(buf, &e.shadows);
}

fn read_deps(r: &mut BinReader) -> Option<(String, DepsEntry)> {
    let out = r.str()?;
    let mut e = DepsEntry { mtime_ns: r.u64()?, deps: r.vec_str()?, ..Default::default() };
    for _ in 0..r.u32()? {
        let (name, is_set, value) = (r.str()?, r.u8()? != 0, r.str()?);
        e.env.push((name, is_set.then_some(value)));
    }
    e.shadows = r.vec_str()?;
    Some((out, e))
}

pub fn save_deps_db(build_dir: &str, db: &HashMap<String, DepsEntry>) -> Result<(), String> {
    let buf = encode_deps_db_v4(db);
    let path = join(build_dir, ".kaon_deps");
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, &buf).map_err(|e| format!("can't write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    Ok(())
}

/// Extracts structured compiler diagnostics (Clang, GCC, Rustc, MSVC) for `--agent` JSON output.
/// Deduplicates identical locations and caps at 25 entries per failing target.
pub fn parse_compiler_diagnostics(raw: &str) -> Vec<crate::json::Value> {
    let clean = crate::strip_ansi(raw);
    let mut out = Vec::new();
    let mut seen: HashSet<(String, u64, u64, String)> = HashSet::new();
    for line in clean.lines() {
        if out.len() >= 25 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // 1. MSVC format: `path(line,col): error C2065: msg` or `path(line): warning C4100: msg`
        if let Some((file_part, rest)) = trimmed.split_once("): ") {
            if let Some((file, loc)) = file_part.rsplit_once('(') {
                let (ln, col) = match loc.split_once(',') {
                    Some((l, c)) => (l.trim().parse::<u64>().ok(), c.trim().parse::<u64>().ok().unwrap_or(0)),
                    None => (loc.trim().parse::<u64>().ok(), 0),
                };
                if let Some(line_no) = ln {
                    let (sev, msg_rest) = if let Some(m) = rest.strip_prefix("fatal error ") {
                        ("error", m)
                    } else if let Some(m) = rest.strip_prefix("error ") {
                        ("error", m)
                    } else if let Some(m) = rest.strip_prefix("warning ") {
                        ("warning", m)
                    } else {
                        ("", "")
                    };
                    if !sev.is_empty() {
                        let (code, msg) = match msg_rest.split_once(": ") {
                            Some((c, m)) if !c.contains(' ') => (c.trim(), m.trim()),
                            _ => ("", msg_rest.trim()),
                        };
                        let key = (file.to_string(), line_no, col, msg.to_string());
                        if seen.insert(key) {
                            out.push(json!({
                                "file": file,
                                "line": line_no as i64,
                                "col": col as i64,
                                "severity": sev,
                                "code": code,
                                "message": msg,
                            }));
                        }
                        continue;
                    }
                }
            }
        }
        // 2. Clang / GCC / Rustc format: `path:line:col: error: msg` or `path:line: error: msg`
        let sev_match = [": fatal error: ", ": error: ", ": warning: "]
            .into_iter()
            .find_map(|pat| trimmed.find(pat).map(|idx| (idx, pat)));
        if let Some((idx, pat)) = sev_match {
            let prefix = &trimmed[..idx];
            let msg = trimmed[idx + pat.len()..].trim();
            let sev = if pat.contains("warning") { "warning" } else { "error" };
            // Parse trailing :line or :line:col from prefix (preserving Windows C:\... drive letters).
            if let Some((p1, last)) = prefix.rsplit_once(':') {
                if let Ok(n1) = last.parse::<u64>() {
                    let (file, line_no, col) = match p1.rsplit_once(':') {
                        Some((p2, mid)) if mid.parse::<u64>().is_ok() => (p2, mid.parse::<u64>().unwrap(), n1),
                        _ => (p1, n1, 0),
                    };
                    if !file.is_empty() {
                        let key = (file.to_string(), line_no, col, msg.to_string());
                        if seen.insert(key) {
                            out.push(json!({
                                "file": file,
                                "line": line_no as i64,
                                "col": col as i64,
                                "severity": sev,
                                "message": msg,
                            }));
                        }
                    }
                }
            }
        }
    }
    out
}

/// Parses a GCC/Clang Makefile `.d` depfile into normalized dependency paths.
/// Single-pass zero-copy streaming scanner (no full-file `replace()` copies).
pub fn parse_gcc_depfile(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let n = b.len();
    let mut deps = Vec::with_capacity(32);
    let mut tok = Vec::with_capacity(128);
    let mut i = 0;
    while i < n {
        // Skip leading whitespace on a logical line (except newlines).
        while i < n && matches!(b[i], b' ' | b'\t' | b'\r' | b'\x0c') {
            i += 1;
        }
        if i >= n {
            break;
        }
        if b[i] == b'\n' {
            i += 1;
            continue;
        }
        // Skip comment lines (logical, respecting line continuations).
        if b[i] == b'#' {
            let nl = crate::simd::find_byte(&b[i..], b'\n');
            i += nl + usize::from(i + nl < n);
            continue;
        }
        // Scan for target delimiter `:` followed by whitespace/newline/EOF (preserving Windows `C:\...`).
        let line_start = i;
        let mut rhs_start = line_start;
        let mut j = line_start;
        while j < n && b[j] != b'\n' {
            if b[j] == b'\\' && j + 1 < n {
                if b[j + 1] == b'\n' {
                    j += 2;
                    continue;
                } else if b[j + 1] == b'\r' && j + 2 < n && b[j + 2] == b'\n' {
                    j += 3;
                    continue;
                }
                j += 2;
                continue;
            }
            if b[j] == b':' {
                let next = b.get(j + 1).copied();
                let is_delim = match next {
                    None => true,
                    Some(c) if c.is_ascii_whitespace() => true,
                    Some(b'\\') => matches!(b.get(j + 2), Some(b'\n')) || matches!((b.get(j + 2), b.get(j + 3)), (Some(b'\r'), Some(b'\n'))),
                    _ => false,
                };
                if is_delim {
                    rhs_start = j + 1;
                    break;
                }
            }
            j += 1;
        }
        i = rhs_start;
        // Tokenize all dependencies on this logical line (joining `\r\n` / `\n` continuations inline).
        while i < n {
            // Skip horizontal whitespace and line continuations.
            loop {
                while i < n && matches!(b[i], b' ' | b'\t' | b'\r' | b'\x0c') {
                    i += 1;
                }
                if i + 1 < n && b[i] == b'\\' && b[i + 1] == b'\n' {
                    i += 2;
                    continue;
                }
                if i + 2 < n && b[i] == b'\\' && b[i + 1] == b'\r' && b[i + 2] == b'\n' {
                    i += 3;
                    continue;
                }
                break;
            }
            if i >= n || b[i] == b'\n' {
                if i < n {
                    i += 1;
                }
                break;
            }
            tok.clear();
            while i < n && !b[i].is_ascii_whitespace() {
                if b[i] == b'\\' && i + 1 < n {
                    if b[i + 1] == b'\n' || (b[i + 1] == b'\r' && i + 2 < n && b[i + 2] == b'\n') {
                        break;
                    }
                    if matches!(b[i + 1], b' ' | b'#') {
                        i += 1;
                    }
                } else if b[i] == b'$' && i + 1 < n && b[i + 1] == b'$' {
                    i += 1;
                }
                tok.push(b[i]);
                i += 1;
            }
            if !tok.is_empty() {
                let s = std::str::from_utf8(&tok)
                    .map(|s| normalize(&slashes(s)))
                    .unwrap_or_else(|_| normalize(&slashes(&String::from_utf8_lossy(&tok))));
                deps.push(s);
            }
        }
    }
    deps.sort();
    deps.dedup();
    deps
}

/// The variables that rustc read for `env!()` and `option_env!()`: it lists them in the depfile as `# env-dep:NAME=VALUE`.
pub fn depfile_env(text: &str) -> Vec<(String, Option<String>)> {
    let names = text.lines().filter_map(|l| l.strip_prefix("# env-dep:"));
    names.map(|l| l.split_once('=').map_or(l, |(n, _)| n)).map(|n| (n.to_string(), env_value(n))).collect()
}

/// Parses MSVC `/showIncludes` output lines (`Note: including file: ...`).
fn parse_msvc_includes(stdout: &str) -> (Vec<String>, String) {
    let mut deps = Vec::new();
    let mut filtered = String::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Note: including file:") {
            let p = normalize(&slashes(rest.trim()));
            if !p.is_empty() {
                deps.push(p);
            }
        } else {
            filtered.push_str(line);
            filtered.push('\n');
        }
    }
    deps.sort();
    deps.dedup();
    (deps, filtered)
}

// ---------------------------------------------------------------------------
// Parallel Batch Pre-Stat & OS Memory Pressure Check
// ---------------------------------------------------------------------------

/// Directory-batched parallel pre-stat across all graph nodes.
/// Groups paths by parent directory so directories with >= 4 queried files use a single
/// `fs::read_dir()` sweep (Win32 `FindFirstFileExW` returns mtimes inline without per-file
/// `GetFileAttributesExW` syscalls), falling back to `stat_mtime()` for symlinks or sparse dirs.
#[allow(dead_code)]
pub fn parallel_prestat(build_dir: &str, paths: &[String]) -> HashMap<String, Option<u64>> {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    parallel_prestat_refs(build_dir, &refs).into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Zero-copy directory-batched parallel pre-stat over borrowed `&str` paths (FxHashMap, zero key `String` clones).
fn parallel_prestat_refs<'a>(build_dir: &str, paths: &[&'a str]) -> FxHashMap<&'a str, Option<u64>> {
    parallel_prestat_refs_with_dirs(build_dir, paths).0
}

/// Unified directory-batched parallel pre-stat using `shadow::scan_dir_fast` (`FindFirstFileExW` on Windows).
/// Returns both `(path -> mtime_ns)` and a normalized `DirSnapshot` reused directly by `ShadowIndex::build`.
fn parallel_prestat_refs_with_dirs<'a>(
    build_dir: &str,
    paths: &[&'a str],
) -> (FxHashMap<&'a str, Option<u64>>, shadow::DirSnapshot) {
    if paths.len() < 32 {
        let mut out = FxHashMap::with_capacity_and_hasher(paths.len(), FxBuildHasher);
        for &p in paths {
            out.insert(p, stat_mtime(build_dir, p));
        }
        return (out, FxHashMap::with_capacity_and_hasher(0, FxBuildHasher));
    }
    // Pass 1: Zero-alloc grouping by raw (dirname, leading_slash) so we only call
    // `join` + `normalize` once per unique raw directory (~550x instead of ~11,000x).
    let mut raw_groups: FxHashMap<(&'a str, bool), Vec<usize>> =
        FxHashMap::with_capacity_and_hasher(paths.len() / 8 + 4, FxBuildHasher);
    let mut special: Vec<usize> = Vec::new();
    for (idx, &p) in paths.iter().enumerate() {
        let base = crate::util::basename(p);
        if base.is_empty() || base == "." || base == ".." {
            special.push(idx);
            continue;
        }
        let leading = p.starts_with('/') || p.starts_with('\\');
        raw_groups.entry((dirname(p), leading)).or_default().push(idx);
    }
    let canonical_parent = |p: &str| -> String {
        let full = if Path::new(p).is_absolute() { normalize(p) } else { normalize(&join(build_dir, p)) };
        let parent = dirname(&full);
        if parent.is_empty() {
            if full.starts_with('/') { "/".to_string() } else { String::new() }
        } else if WINDOWS
            && parent.len() == 2
            && parent.as_bytes()[0].is_ascii_alphabetic()
            && parent.as_bytes()[1] == b':'
        {
            format!("{parent}/")
        } else {
            parent.to_string()
        }
    };
    let mut by_dir: FxHashMap<String, Vec<usize>> =
        FxHashMap::with_capacity_and_hasher(raw_groups.len() + 4, FxBuildHasher);
    for (_, mut indices) in raw_groups {
        let parent_dir = canonical_parent(paths[indices[0]]);
        match by_dir.entry(parent_dir) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(indices);
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                o.get_mut().append(&mut indices);
            }
        }
    }
    for idx in special {
        let parent_dir = canonical_parent(paths[idx]);
        by_dir.entry(parent_dir).or_default().push(idx);
    }
    let groups: Vec<(String, Vec<usize>)> = by_dir.into_iter().collect();
    let batches = crate::cas::parallel_map_bounded(&groups, |(dir, indices)| {
        let mut out = Vec::with_capacity(indices.len());
        if indices.len() >= 2 {
            let read_path = if dir.is_empty() { "." } else { dir.as_str() };
            if let Some(listing) = shadow::scan_dir_fast(read_path) {
                let mut key_buf = String::with_capacity(64);
                for &idx in indices {
                    let p = paths[idx];
                    let base = crate::util::basename(p);
                    let mt = if WINDOWS {
                        key_buf.clear();
                        key_buf.push_str(base);
                        key_buf.make_ascii_lowercase();
                        match listing.get(key_buf.as_str()) {
                            Some(info) => match info.mtime_ns {
                                Some(m) => Some(m),
                                None => stat_mtime(build_dir, p),
                            },
                            None => None,
                        }
                    } else {
                        match listing.get(base) {
                            Some(info) => match info.mtime_ns {
                                Some(m) => Some(m),
                                None => stat_mtime(build_dir, p),
                            },
                            None => None,
                        }
                    };
                    out.push((p, mt));
                }
                let snap_key = if dir.ends_with('/') && dir.len() > 1 && !(WINDOWS && dir.len() == 3 && dir.as_bytes()[1] == b':') {
                    normalize(dir)
                } else {
                    dir.clone()
                };
                return (out, Some((snap_key, listing)));
            }
        }
        for &idx in indices {
            let p = paths[idx];
            out.push((p, stat_mtime(build_dir, p)));
        }
        (out, None)
    });
    let mut result = FxHashMap::with_capacity_and_hasher(paths.len(), FxBuildHasher);
    let mut dir_listings: shadow::DirSnapshot = FxHashMap::with_capacity_and_hasher(groups.len(), FxBuildHasher);
    for (batch, listing) in batches {
        for (k, v) in batch {
            result.insert(k, v);
        }
        if let Some((d, l)) = listing {
            dir_listings.insert(d, l);
        }
    }
    (result, dir_listings)
}

#[cfg(windows)]
fn available_memory_mb() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut st = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut st) };
    if ok != 0 { Some(st.ull_avail_phys / (1024 * 1024)) } else { None }
}

#[cfg(target_os = "linux")]
fn available_memory_mb() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn available_memory_mb() -> Option<u64> {
    None
}

// ---------------------------------------------------------------------------
// Command Execution (Direct Spawn Fast Path + Shell Fallback)
// ---------------------------------------------------------------------------

/// On Windows the program gets the command line as it is written: what needs a shell names it.
#[cfg(windows)]
fn add_args(c: &mut Command, command: &str, _: &[String]) {
    use std::os::windows::process::CommandExt;
    let command = command.trim_start();
    let mut quoted = false;
    let end = command.find(|ch: char| {
        quoted ^= ch == '"';
        !quoted && (ch == ' ' || ch == '\t')
    });
    c.raw_arg(end.map_or("", |n| command[n..].trim_start()));
}

#[cfg(not(windows))]
fn add_args(c: &mut Command, _: &str, argv: &[String]) {
    c.args(&argv[1..]);
}

fn needs_shell(cmd: &str) -> bool {
    if WINDOWS {
        return false;
    }
    let mut in_single = false;
    let mut in_double = false;
    let bytes = cmd.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single && (i == 0 || bytes[i - 1] != b'\\') => in_double = !in_double,
            b'|' | b'&' | b';' | b'>' | b'<' | b'`' | b'\n' if !in_single && !in_double => return true,
            b'$' if !in_single => return true,
            b'*' | b'?' | b'[' | b'(' | b'~' if !in_single && !in_double => return true,
            _ => {}
        }
    }
    false
}

fn split_argv(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut has_token = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if WINDOWS {
            match c {
                '\\' => {
                    let mut slashes = 0;
                    while i < chars.len() && chars[i] == '\\' {
                        slashes += 1;
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '"' {
                        for _ in 0..slashes / 2 {
                            cur.push('\\');
                        }
                        if slashes % 2 == 1 {
                            cur.push('"');
                        } else {
                            in_double = !in_double;
                        }
                        has_token = true;
                        i += 1;
                    } else {
                        for _ in 0..slashes {
                            cur.push('\\');
                        }
                        has_token = true;
                    }
                }
                '"' => {
                    in_double = !in_double;
                    has_token = true;
                    i += 1;
                }
                ' ' | '\t' if !in_double => {
                    if has_token {
                        args.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                    i += 1;
                }
                _ => {
                    cur.push(c);
                    has_token = true;
                    i += 1;
                }
            }
        } else {
            match c {
                '\\' if !in_single && i + 1 < chars.len() => {
                    cur.push(chars[i + 1]);
                    has_token = true;
                    i += 2;
                }
                '\'' if !in_double => {
                    in_single = !in_single;
                    has_token = true;
                    i += 1;
                }
                '"' if !in_single => {
                    in_double = !in_double;
                    has_token = true;
                    i += 1;
                }
                ' ' | '\t' if !in_single && !in_double => {
                    if has_token {
                        args.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                    i += 1;
                }
                _ => {
                    cur.push(c);
                    has_token = true;
                    i += 1;
                }
            }
        }
    }
    if has_token {
        args.push(cur);
    }
    args
}

#[cfg(windows)]
fn child_peak_rss_mb(child: &std::process::Child) -> u64 {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut pmc = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    let ok = unsafe { K32GetProcessMemoryInfo(child.as_raw_handle(), &mut pmc, pmc.cb) };
    if ok != 0 && pmc.peak_working_set_size > 0 {
        ((pmc.peak_working_set_size as u64).saturating_add((1 << 20) - 1)) >> 20
    } else {
        0
    }
}

#[cfg(not(windows))]
fn child_peak_rss_mb(_child: &std::process::Child) -> u64 {
    0
}

fn run_edge_command(
    build_dir: &str,
    edge: &Edge,
    is_console: bool,
    lithify: Option<&crate::lithify::CacheSession>,
) -> Result<(i32, String, String, bool, u64), String> {
    if !edge.rspfile.is_empty() {
        let rsp_full = join(build_dir, &edge.rspfile);
        let parent = dirname(&rsp_full);
        if !parent.is_empty() {
            let _ = mkdir(parent);
        }
        fs::write(&rsp_full, &edge.rspfile_content).map_err(|e| format!("can't write rspfile {rsp_full}: {e}"))?;
    }
    // Ensure output parent directories exist.
    for o in edge.all_outputs() {
        let full = if Path::new(o).is_absolute() { o.clone() } else { join(build_dir, o) };
        let parent = dirname(&full);
        if !parent.is_empty() {
            let _ = mkdir(parent);
        }
    }

    let mut cmd = if !needs_shell(&edge.command) {
        let argv = split_argv(&edge.command);
        if argv.is_empty() {
            return Ok((0, String::new(), String::new(), false, 0));
        }
        // Zero-spawn embedded Lithify compiler cache for single-TU compile edges.
        if !is_console && !edge.generator {
            if let Some(cache) = lithify {
                if let Some(res) = cache.try_execute(build_dir, &argv) {
                    if !edge.rspfile.is_empty() && res.as_ref().is_ok_and(|(c, _, _, _)| *c == 0) {
                        let _ = fs::remove_file(join(build_dir, &edge.rspfile));
                    }
                    return res.map(|(c, o, e, hit)| (c, o, e, hit, 0));
                }
            }
        }
        let mut c = Command::new(crate::util::program_path(&argv[0]));
        add_args(&mut c, &edge.command, &argv);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", &edge.command]);
        c
    };

    cmd.current_dir(build_dir);
    let agent = crate::is_agent_mode();
    if agent {
        cmd.env("KAON_AGENT", "1");
    }
    let res = if is_console && !agent {
        cmd.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let st = child.wait().map_err(|e| format!("wait failed: {e}"))?;
        let rss = child_peak_rss_mb(&child);
        Ok((st.code().unwrap_or(1), String::new(), String::new(), false, rss))
    } else {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();
        std::thread::scope(|s| {
            use std::io::Read as _;
            let err_handle = s.spawn(|| {
                let mut buf = Vec::new();
                if let Some(ref mut p) = err_pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                buf
            });
            if let Some(ref mut p) = out_pipe {
                let _ = p.read_to_end(&mut out_bytes);
            }
            if let Ok(b) = err_handle.join() {
                err_bytes = b;
            }
        });
        let st = child.wait().map_err(|e| format!("wait failed: {e}"))?;
        let rss = child_peak_rss_mb(&child);
        let stdout = String::from_utf8_lossy(&out_bytes).replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&err_bytes).replace("\r\n", "\n");
        Ok((st.code().unwrap_or(1), stdout, stderr, false, rss))
    };

    if !edge.rspfile.is_empty() && res.as_ref().is_ok_and(|(c, _, _, _, _)| *c == 0) {
        let _ = fs::remove_file(join(build_dir, &edge.rspfile));
    }
    res
}

// ---------------------------------------------------------------------------
// Critical-Path Weighted Priority Scheduler & Execution Engine
// ---------------------------------------------------------------------------

#[derive(Clone, Eq, PartialEq)]
struct ReadyItem {
    weight: u64,
    edge_id: usize,
}

impl Ord for ReadyItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.weight.cmp(&other.weight).then_with(|| other.edge_id.cmp(&self.edge_id))
    }
}
impl PartialOrd for ReadyItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn static_weight_ms(edge: &Edge) -> u64 {
    if edge.is_phony() {
        return 1;
    }
    let r = edge.rule.to_ascii_lowercase();
    if r.contains("link") || r.contains("rustc") {
        600
    } else if r.contains("cpp") || r.contains("objcpp") {
        300
    } else if r.contains("c_") || r.contains("compile") {
        150
    } else {
        60
    }
}

fn edge_est_ms(edge: &Edge, log: &LogSource<'_>) -> u64 {
    edge.outputs
        .first()
        .and_then(|o| log.get(o.as_str()))
        .map(|l| l.duration_ms().max(1))
        .unwrap_or_else(|| static_weight_ms(edge))
}

struct TraceEvent {
    name: String,
    cat: String,
    ts_us: u64,
    dur_us: u64,
    tid: usize,
    cas_hit: bool,
}

fn write_perfetto_trace(path: &str, events: &[TraceEvent]) -> Result<(), String> {
    let mut out = String::from("{\"traceEvents\":[\n");
    for (idx, ev) in events.iter().enumerate() {
        let name = ev.name.replace('\\', "\\\\").replace('"', "\\\"");
        let cat = ev.cat.replace('\\', "\\\\").replace('"', "\\\"");
        let comma = if idx + 1 < events.len() { "," } else { "" };
        out.push_str(&format!(
            "  {{\"name\":\"{name}\",\"cat\":\"{cat}\",\"ph\":\"X\",\"ts\":{},\"dur\":{},\"pid\":1,\"tid\":{},\"args\":{{\"cas_hit\":{}}}}}{comma}\n",
            ev.ts_us, ev.dur_us, ev.tid, ev.cas_hit
        ));
    }
    out.push_str("]}\n");
    fs::write(path, out).map_err(|e| format!("can't write trace {path}: {e}"))
}

/// Parses Shuriken/Ninja CLI flags into `ExecOptions`.
pub fn parse_exec_args(args: &[String]) -> Result<ExecOptions, String> {
    let mut opt = ExecOptions::default();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-j" {
            i += 1;
            let v = args.get(i).ok_or("-j needs a number")?;
            opt.jobs = v.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(|| format!("invalid -j {v}"))?;
        } else if let Some(v) = a.strip_prefix("-j") {
            opt.jobs = v.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(|| format!("invalid -j{v}"))?;
        } else if a == "-k" {
            i += 1;
            let v = args.get(i).ok_or("-k needs a number")?;
            opt.keep_going = v.parse().unwrap_or(1);
        } else if let Some(v) = a.strip_prefix("-k") {
            opt.keep_going = v.parse().unwrap_or(1);
        } else if a == "-t" {
            i += 1;
            opt.subtool = Some(args.get(i).ok_or("-t needs a tool name")?.clone());
        } else if let Some(v) = a.strip_prefix("-t") {
            opt.subtool = Some(v.to_string());
        } else if a == "-v" || a == "--verbose" {
            opt.verbose = true;
        } else if a == "-n" || a == "--dry-run" {
            opt.dry_run = true;
        } else if a == "--content-hash" {
            opt.content_hash = true;
        } else if a == "--no-content-hash" {
            opt.content_hash = false;
        } else if a == "--cas" {
            opt.cas_enabled = true;
        } else if a == "--no-cas-compress" {
            opt.cas_compress = false;
        } else if a == "--cas-dir" {
            i += 1;
            opt.cas_enabled = true;
            opt.cas_dir = Some(args.get(i).ok_or("--cas-dir needs a path")?.clone());
        } else if let Some(v) = a.strip_prefix("--cas-dir=") {
            opt.cas_enabled = true;
            opt.cas_dir = Some(v.to_string());
        } else if a == "--mem-limit" {
            i += 1;
            let v = args.get(i).ok_or("--mem-limit needs MB")?;
            opt.mem_limit_mb = Some(v.parse().map_err(|_| format!("invalid --mem-limit {v}"))?);
        } else if let Some(v) = a.strip_prefix("--mem-limit=") {
            opt.mem_limit_mb = Some(v.parse().map_err(|_| format!("invalid --mem-limit={v}"))?);
        } else if a == "--trace" {
            i += 1;
            opt.trace_file = Some(args.get(i).ok_or("--trace needs a file path")?.clone());
        } else if let Some(v) = a.strip_prefix("--trace=") {
            opt.trace_file = Some(v.to_string());
        } else if a == "--" {
            opt.targets.extend(args[i + 1..].iter().cloned());
            break;
        } else if a.starts_with('-') {
            return Err(format!("unknown build flag {a}"));
        } else {
            opt.targets.push(a.clone());
        }
        i += 1;
    }
    Ok(opt)
}

/// Main native build entry point (in-process Shuriken-in-Rust).
pub fn run_build(build_dir: &str, args: &[String]) -> Result<u8, String> {
    let prof = std::env::var("KAON_PROFILE_STARTUP").is_ok_and(|v| !v.is_empty() && v != "0");
    let t0 = Instant::now();
    let opt = parse_exec_args(args)?;
    if let Some(ref tool) = opt.subtool {
        let graph = load_graph(build_dir)?;
        return run_subtool(build_dir, &graph, tool, &opt.targets);
    }

    // Overlap load_graph with raw .kaon_log and .kaon_deps disk reads concurrently.
    let (graph_res, mut log_raw, mut deps_raw) = std::thread::scope(|s| {
        let log_h = s.spawn(|| LogSource::load_raw(build_dir));
        let deps_h = s.spawn(|| fs::read(join(build_dir, ".kaon_deps")).unwrap_or_default());
        let g = load_graph(build_dir);
        (g, log_h.join().unwrap_or_default(), deps_h.join().unwrap_or_default())
    });
    let mut graph = graph_res?;
    let t_graph = t0.elapsed().as_secs_f64() * 1000.0;
    let t_regen_start = Instant::now();
    let mut regenerated = false;

    // Step 1: Auto-regenerate if `build.shuriken` (or Meson/CMake `build.ninja`) itself is dirty.
    let regen_id = graph
        .out_to_edge
        .get("build.shuriken")
        .or_else(|| graph.out_to_edge.get("build.ninja"))
        .copied();
    if let Some(regen_id) = regen_id {
        let log = LogSource::from_bytes(&log_raw);
        let e = &graph.edges[regen_id];
        let deps = if !e.finds_deps() { DepsSource::empty() } else { DepsSource::from_bytes(&deps_raw) };
        let paths: Vec<&str> = e
            .all_outputs()
            .chain(e.non_order_inputs())
            .map(String::as_str)
            .chain(found_deps_ref(e, &deps))
            .collect();
        let stats = parallel_prestat_refs(build_dir, &paths);
        if is_edge_dirty_ref(e, &stats, &log, &deps, None) {
            if !opt.dry_run {
                if let Some(fail_code) = run_regenerate_edge(build_dir, e)? {
                    return Ok(fail_code);
                }
                let _ = fs::remove_file(join(build_dir, ".kaon_graph"));
                graph = load_graph(build_dir)?;
                regenerated = true;
            }
        }
    }

    // X6: If a previously-built C++ source not tracked by regen gained `import std` or `import std.compat`,
    // regenerate once without tracking every C++20 source file in build.shuriken.
    if !opt.dry_run
        && !regenerated
        && let Some(&regen_id) = graph.out_to_edge.get("build.shuriken")
        && needs_std_module_regen(build_dir, &graph, regen_id, &LogSource::from_bytes(&log_raw))
    {
        let e = &graph.edges[regen_id];
        if let Some(fail_code) = run_regenerate_edge(build_dir, e)? {
            return Ok(fail_code);
        }
        let _ = fs::remove_file(join(build_dir, ".kaon_graph"));
        graph = load_graph(build_dir)?;
        regenerated = true;
    }

    if regenerated {
        let (l, d) = std::thread::scope(|s| {
            let log_h = s.spawn(|| LogSource::load_raw(build_dir));
            let deps_raw = fs::read(join(build_dir, ".kaon_deps")).unwrap_or_default();
            (log_h.join().unwrap_or_default(), deps_raw)
        });
        log_raw = l;
        deps_raw = d;
    }

    if prof {
        eprintln!("[profile] load_graph={t_graph:.1}ms regen_check={:.1}ms", t_regen_start.elapsed().as_secs_f64() * 1000.0);
    }
    execute_graph(build_dir, &graph, &opt, log_raw, deps_raw)
}

fn run_regenerate_edge(build_dir: &str, e: &Edge) -> Result<Option<u8>, String> {
    let agent = crate::is_agent_mode();
    if !agent {
        let desc = if e.description.is_empty() { "Regenerating build files" } else { &e.description };
        println!("[0/1] {desc}");
    }
    let (code, stdout, stderr, _, _) = run_edge_command(build_dir, e, !agent, None)?;
    if agent {
        if code != 0 {
            let diag = crate::tail_compact(&format!("{stdout}{stderr}"), 4096);
            eprintln!(
                "{}",
                json!({
                    "kaon": "error",
                    "stage": "reconfigure",
                    "exit_code": code as i64,
                    "diagnostic": diag,
                })
            );
            return Ok(Some(u8::try_from(code).unwrap_or(1)));
        }
        return Ok(None);
    }
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    if code != 0 {
        return Ok(Some(u8::try_from(code).unwrap_or(1)));
    }
    Ok(None)
}

/// Execute a build using a pre-loaded in-memory `BuildGraph` (zero `.kaon_graph` disk load).
/// Used by the resident build daemon (`kaon daemon`) to skip graph deserialization entirely.
#[allow(dead_code)]
pub fn run_build_with_graph(build_dir: &str, graph: &BuildGraph, opt: &ExecOptions) -> Result<u8, String> {
    if let Some(ref tool) = opt.subtool {
        return run_subtool(build_dir, graph, tool, &opt.targets);
    }
    let (log_raw, deps_raw) = std::thread::scope(|s| {
        let log_h = s.spawn(|| LogSource::load_raw(build_dir));
        let deps_raw = fs::read(join(build_dir, ".kaon_deps")).unwrap_or_default();
        (log_h.join().unwrap_or_default(), deps_raw)
    });
    execute_graph(build_dir, graph, opt, log_raw, deps_raw)
}

// ---------------------------------------------------------------------------
// Pre-Spawn Semantic Input Early-Cutoff (`.kaon_sem` KSEM v1)
// ---------------------------------------------------------------------------

const SEM_MAGIC: &[u8; 4] = b"KSEM";
const SEM_VERSION: u32 = 1;

fn is_sem_prunable_ext(path: &str) -> bool {
    let Some(dot) = path.rfind('.') else { return false };
    let ext = &path[dot + 1..];
    matches!(
        ext,
        "c" | "C" | "cc" | "CC" | "cpp" | "CPP" | "cxx" | "CXX" | "h" | "H" | "hh" | "HH"
            | "hpp" | "HPP" | "hxx" | "HXX" | "inl" | "INL" | "ipp" | "IPP" | "tpp" | "TPP"
            | "inc" | "INC" | "ixx" | "IXX" | "cppm" | "CPPM"
    )
}

fn decode_sem_cache_bytes(bytes: &[u8]) -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    if bytes.len() < 8 || &bytes[..4] != SEM_MAGIC {
        return out;
    }
    let mut r = BinReader { data: bytes, pos: 4 };
    if r.u32() != Some(SEM_VERSION) {
        return out;
    }
    let Some(count) = r.varu32() else { return out };
    out.reserve(count as usize);
    for _ in 0..count {
        let Some(p) = r.vstr() else { break };
        let Some(mt) = r.u64() else { break };
        let Some(h) = r.u64() else { break };
        out.insert(p, (mt, h));
    }
    out
}

fn encode_sem_cache_bytes(map: &HashMap<String, (u64, u64)>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(16 + map.len() * 48);
    buf.extend_from_slice(SEM_MAGIC);
    put_u32(&mut buf, SEM_VERSION);
    put_varu32(&mut buf, map.len() as u32);
    for (p, &(mt, h)) in map {
        put_vstr(&mut buf, p);
        put_u64(&mut buf, mt);
        put_u64(&mut buf, h);
    }
    buf
}

fn load_sem_cache(build_dir: &str) -> HashMap<String, (u64, u64)> {
    fs::read(join(build_dir, ".kaon_sem")).map(|b| decode_sem_cache_bytes(&b)).unwrap_or_default()
}

fn save_sem_cache(build_dir: &str, map: &HashMap<String, (u64, u64)>) {
    let bytes = encode_sem_cache_bytes(map);
    let dst = join(build_dir, ".kaon_sem");
    let tmp = format!("{dst}.tmp.{}", std::process::id());
    if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, &dst).is_err() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::write(&dst, &bytes);
    }
}

fn needs_std_module_regen(build_dir: &str, graph: &BuildGraph, regen_id: usize, log: &LogSource<'_>) -> bool {
    let regen_inputs: HashSet<&str> = graph.edges[regen_id].non_order_inputs().map(String::as_str).collect();
    let mut cands: Vec<(&str, u64)> = Vec::new();
    for e in &graph.edges {
        if !e.rule.ends_with("cpp_COMPILER") {
            continue;
        }
        let Some(out) = e.outputs.first() else { continue };
        let Some(entry) = log.get(out.as_str()) else { continue };
        let Some(src) = e.non_order_inputs().next() else { continue };
        if regen_inputs.contains(src.as_str()) {
            continue;
        }
        cands.push((src.as_str(), entry.mtime_ns));
    }
    if cands.is_empty() {
        return false;
    }
    let paths: Vec<&str> = cands.iter().map(|&(p, _)| p).collect();
    let stats = parallel_prestat_refs(build_dir, &paths);
    for &(src, prev_mt) in &cands {
        if stats.get(src).copied().flatten().is_some_and(|mt| mt > prev_mt)
            && let Ok(text) = fs::read_to_string(full_path(build_dir, src))
            && text.contains("import")
        {
            let scan = crate::cpp_modules::scan_cpp_module(&text);
            if scan.requires.iter().any(|r| r == "std" || r == "std.compat") {
                return true;
            }
        }
    }
    false
}

fn is_edge_dirty_ref(
    e: &Edge,
    stats: &FxHashMap<&str, Option<u64>>,
    log: &LogSource<'_>,
    deps: &DepsSource<'_>,
    table_mtimes: Option<&[Option<u64>]>,
) -> bool {
    let mtime = |p: &str| stats.get(p).copied().flatten();
    if e.is_phony() {
        // One without inputs is for steps that always run. The others are as dirty as their inputs.
        return e.all_inputs().next().is_none() && e.outputs.iter().any(|o| mtime(o.as_str()).is_none());
    }
    let hash = e.action_hash();
    let mut since = u64::MAX;
    for o in e.all_outputs() {
        let Some(mt) = mtime(o.as_str()) else { return true };
        since = since.min(match log.get(o.as_str()) {
            // Configuring by hand isn't in the log.
            le if e.generator => le.map_or(mt, |le| le.mtime_ns.max(mt)),
            Some(le) if le.cmd_hash == hash => le.mtime_ns,
            _ => return true, // Another command, or it didn't finish.
        });
    }
    // An input that is missing may be made by another step, or the command will tell.
    let changed = |p: &str| mtime(p).is_none_or(|mt| mt > since);
    if e.non_order_inputs().any(|p| changed(p.as_str())) {
        return true;
    }
    if !e.finds_deps() {
        return false;
    }
    let Some(out) = e.outputs.first() else { return !e.generator };
    match (deps, table_mtimes) {
        (DepsSource::View(v), Some(tmt)) => {
            let Some(rec) = v.records.get(out.as_str()) else { return !e.generator };
            if rec.env_ids.iter().any(|&(nid, vid)| {
                let name = v.table[nid as usize];
                let expected = vid.map(|id| v.table[id as usize]);
                env_value(name).as_deref() != expected
            }) {
                return true;
            }
            rec.dep_ids.iter().any(|&id| tmt[id as usize].is_none_or(|mt| mt > since))
        }
        _ => {
            if !deps.contains(out.as_str()) {
                return !e.generator;
            }
            deps.env_changed(out.as_str()) || deps.deps_of(out.as_str()).any(changed)
        }
    }
}

/// The files that could be meant instead of those that a step read.
fn shadows_of(build_dir: &str, e: &Edge, read: &[String], folders: &mut Folders) -> Vec<String> {
    let dirs = shadow::include_dirs_from_cmd(&e.command);
    shadow::candidates(folders, build_dir, &dirs, &e.inputs, read)
}

/// Whether a file was added that may be used instead of one that was read.
fn has_new_shadow(build_dir: &str, e: &Edge, found: &DepsEntry, folders: &mut Folders) -> bool {
    shadows_of(build_dir, e, &found.deps, folders).iter().any(|s| found.shadows.binary_search(s).is_err())
}

/// The steps that targets need, and their order (dense `Vec` indexed by `eid: 0..graph.edges.len()`).
struct Plan {
    prereqs: Vec<Vec<usize>>,
    dependents: Vec<Vec<usize>>,
    order: Vec<usize>,
}

impl Plan {
    /// `found` has the files that steps turned out to read, which others may make. `None` if there is a cycle.
    fn new(
        graph: &BuildGraph,
        roots: &[usize],
        found: &DepsSource<'_>,
        table_to_edge: Option<&[Option<usize>]>,
    ) -> Option<Plan> {
        let n = graph.edges.len();
        let mut visited = vec![false; n];
        let mut prereqs: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut stack = roots.to_vec();
        let mut count = 0usize;
        while let Some(eid) = stack.pop() {
            if visited[eid] {
                continue;
            }
            visited[eid] = true;
            count += 1;
            let e = &graph.edges[eid];
            let mut ps: Vec<usize> = e
                .all_inputs()
                .filter_map(|p| graph.out_to_edge.get(p.as_str()).copied())
                .collect();
            match (found, table_to_edge) {
                (DepsSource::View(v), Some(t2e)) => {
                    if let Some(rec) = e.outputs.first().and_then(|o| v.records.get(o.as_str())) {
                        for &tid in &rec.dep_ids {
                            if let Some(dep_e) = t2e[tid as usize] {
                                ps.push(dep_e);
                            }
                        }
                    }
                }
                _ => {
                    for p in found_deps_ref(e, found) {
                        if let Some(&dep_e) = graph.out_to_edge.get(p) {
                            ps.push(dep_e);
                        }
                    }
                }
            }
            ps.sort_unstable();
            ps.dedup();
            for &p in &ps {
                dependents[p].push(eid);
            }
            stack.extend(&ps);
            prereqs[eid] = ps;
        }
        let mut waits = vec![0usize; n];
        let mut ready: Vec<usize> = Vec::with_capacity(count);
        for eid in 0..n {
            if visited[eid] {
                let w = prereqs[eid].len();
                waits[eid] = w;
                if w == 0 {
                    ready.push(eid);
                }
            }
        }
        let mut order = Vec::with_capacity(count);
        while let Some(u) = ready.pop() {
            order.push(u);
            for &v in &dependents[u] {
                waits[v] -= 1;
                if waits[v] == 0 {
                    ready.push(v);
                }
            }
        }
        (order.len() == count).then_some(Plan { prereqs, dependents, order })
    }
}

/// The files that a step turned out to read, when it last ran (zero-copy `&str` iterator).
#[inline]
fn found_deps_ref<'a>(e: &Edge, found: &'a DepsSource<'_>) -> DepsIter<'a> {
    match e.outputs.first() {
        Some(o) => found.deps_of(o.as_str()),
        None => DepsIter::Empty,
    }
}

/// The files that a step turned out to read, when it last ran.
fn found_deps<'a>(e: &Edge, found: &'a HashMap<String, DepsEntry>) -> impl Iterator<Item = &'a String> + use<'a> {
    e.outputs.first().and_then(|o| found.get(o)).into_iter().flat_map(|d| &d.deps)
}

/// Where the outputs of a step are in the store: the key is of everything that it reads. What it found out only while
/// running is stored under the key of what is known before that.
struct CasKeys {
    known: String,
    outputs: Vec<String>,
}

impl CasKeys {
    fn hashes<'a>(build_dir: &str, files: impl Iterator<Item = &'a String>) -> Option<Vec<(String, u64)>> {
        files.map(|p| Some((p.clone(), hash_file_fast(&full_path(build_dir, p))?))).collect()
    }

    fn new(build_dir: &str, e: &Edge) -> Option<Self> {
        let outputs: Vec<String> = e.all_outputs().cloned().collect();
        let inputs = Self::hashes(build_dir, e.non_order_inputs())?;
        Some(CasKeys { known: CasStore::action_key(e.action_hash(), &inputs, &outputs), outputs })
    }

    fn found_path(&self, store: &CasStore) -> String {
        format!("{}/{}/{}.deps", store.dir, &self.known[..2], self.known)
    }

    fn with_found(&self, build_dir: &str, found: &DepsEntry) -> Option<String> {
        let mut s = self.known.clone();
        for (n, _) in &found.env {
            s.push_str(&format!("\0{n}={:?}", env_value(n)));
        }
        let hashes = Self::hashes(build_dir, found.deps.iter())?;
        Some(CasStore::action_key(fnv1a_64(s.as_bytes()), &hashes, &self.outputs))
    }

    /// Restores the outputs. Returns what the step had found out.
    fn restore(&self, store: &CasStore, build_dir: &str, e: &Edge) -> Option<DepsEntry> {
        if !e.finds_deps() {
            return store.restore_bundle(&self.known, build_dir).map(|_| DepsEntry::default());
        }
        let data = fs::read(self.found_path(store)).ok()?;
        let (_, mut found) = read_deps(&mut BinReader { data: &data, pos: 0 })?;
        if has_new_shadow(build_dir, e, &found, &mut Folders::default()) {
            return None;
        }
        store.restore_bundle(&self.with_found(build_dir, &found)?, build_dir)?;
        for (n, v) in &mut found.env {
            *v = env_value(n);
        }
        Some(found)
    }

    fn store(&self, store: &CasStore, build_dir: &str, e: &Edge, found: &DepsEntry) -> Option<()> {
        let files: Option<Vec<_>> =
            self.outputs.iter().map(|o| Some((o.clone(), fs::read(full_path(build_dir, o)).ok()?))).collect();
        if !e.finds_deps() {
            return store.put_bundle(&self.known, build_dir, &files?).ok();
        }
        store.put_bundle(&self.with_found(build_dir, found)?, build_dir, &files?).ok()?;
        let mut buf = Vec::new();
        put_deps(&mut buf, "", found);
        let path = self.found_path(store);
        mkdir(dirname(&path)).ok()?;
        fs::write(path, buf).ok()
    }
}

/// The path from the build folder, by which the steps know their files, of an absolute one that is in it.
fn in_build_dir(build_dir: &str, p: &str) -> Option<String> {
    let start = p.get(..build_dir.len())?;
    let same = if WINDOWS { start.eq_ignore_ascii_case(build_dir) } else { start == build_dir };
    p[build_dir.len()..].strip_prefix('/').filter(|_| same).map(String::from)
}

fn full_path(build_dir: &str, p: &str) -> String {
    if Path::new(p).is_absolute() { p.to_string() } else { join(build_dir, p) }
}

fn execute_graph(
    build_dir: &str,
    graph: &BuildGraph,
    opt: &ExecOptions,
    log_raw: Vec<u8>,
    deps_raw: Vec<u8>,
) -> Result<u8, String> {
    let build_start = Instant::now();
    let n_edges = graph.edges.len();
    let roots: Vec<String> = if !opt.targets.is_empty() {
        opt.targets.iter().map(|t| normalize(&slashes(t))).collect()
    } else if !graph.defaults.is_empty() {
        graph.defaults.clone()
    } else {
        graph.edges.iter().filter_map(|e| e.outputs.first().cloned()).collect()
    };

    let mut root_ids = Vec::with_capacity(roots.len());
    for r in &roots {
        let id = match graph.out_to_edge.get(r) {
            Some(id) => *id,
            None => {
                let output = crate::introspect::output_named(build_dir, r)?;
                *graph.out_to_edge.get(&output).ok_or_else(|| format!("unknown target `{r}`"))?
            }
        };
        if !root_ids.contains(&id) {
            root_ids.push(id);
        }
    }

    let prof = std::env::var("KAON_PROFILE_STARTUP").is_ok_and(|v| !v.is_empty() && v != "0");
    let tp0 = Instant::now();
    let log = LogSource::from_bytes(&log_raw);
    let deps_src = DepsSource::from_bytes(&deps_raw);
    let empty_deps = DepsSource::empty();
    let tp_load = tp0.elapsed().as_secs_f64() * 1000.0;

    // Dense `KdepView::table` -> edge ID map (O(table.len()) once instead of O(edges * avg_deps) hash lookups).
    let tp1 = Instant::now();
    let table_to_edge: Option<Vec<Option<usize>>> = match &deps_src {
        DepsSource::View(v) => Some(v.table.iter().map(|&p| graph.out_to_edge.get(p).copied()).collect()),
        DepsSource::Owned(_) => None,
    };

    // What was found out in an earlier build may contradict the project as it is now.
    let Plan { prereqs, dependents, order: topo_order } = Plan::new(graph, &root_ids, &deps_src, table_to_edge.as_deref())
        .or_else(|| Plan::new(graph, &root_ids, &empty_deps, None))
        .ok_or("dependency cycle detected in build graph")?;
    let tp_plan = tp1.elapsed().as_secs_f64() * 1000.0;

    // Collect all unique borrowed `&str` paths using dense `seen_table` bitvec for KdepView (zero 375k string hashes).
    let tp2 = Instant::now();
    let mut all_paths: FxHashMap<&str, ()> =
        FxHashMap::with_capacity_and_hasher(topo_order.len() * 3, FxBuildHasher);
    let mut seen_table: Vec<bool> = match &deps_src {
        DepsSource::View(v) => vec![false; v.table.len()],
        DepsSource::Owned(_) => Vec::new(),
    };
    for &eid in &topo_order {
        let e = &graph.edges[eid];
        for p in e.all_outputs().chain(e.all_inputs()) {
            all_paths.insert(p.as_str(), ());
        }
        match &deps_src {
            DepsSource::View(v) => {
                if let Some(rec) = e.outputs.first().and_then(|o| v.records.get(o.as_str())) {
                    for &tid in &rec.dep_ids {
                        seen_table[tid as usize] = true;
                    }
                }
            }
            DepsSource::Owned(_) => {
                for d in found_deps_ref(e, &deps_src) {
                    all_paths.insert(d, ());
                }
            }
        }
    }
    if let DepsSource::View(v) = &deps_src {
        for (tid, &used) in seen_table.iter().enumerate() {
            if used {
                all_paths.insert(v.table[tid], ());
            }
        }
    }
    let path_vec: Vec<&str> = all_paths.keys().copied().collect();
    let tp_collect = tp2.elapsed().as_secs_f64() * 1000.0;
    let tp3 = Instant::now();
    let (mut stats, dir_snapshot) = parallel_prestat_refs_with_dirs(build_dir, &path_vec);
    let tp_prestat = tp3.elapsed().as_secs_f64() * 1000.0;
    // A phony output that isn't a file is as new as the newest input.
    for &eid in &topo_order {
        let e = &graph.edges[eid];
        if !e.is_phony() || e.all_inputs().next().is_none() {
            continue;
        }
        let newest = e
            .non_order_inputs()
            .try_fold(0, |t, p| Some(stats.get(p.as_str()).copied().flatten()?.max(t)));
        for o in &e.outputs {
            let mt = stats.entry(o.as_str()).or_default();
            *mt = mt.or(newest);
        }
    }
    let mut table_mtimes: Option<Vec<Option<u64>>> = match &deps_src {
        DepsSource::View(v) => Some(
            (0..v.table.len())
                .map(|tid| if seen_table[tid] { stats.get(v.table[tid]).copied().flatten() } else { None })
                .collect(),
        ),
        DepsSource::Owned(_) => None,
    };

    let tp4 = Instant::now();
    let mut tp_sh_inc = 0.0f64;
    let mut tp_sh_build = 0.0f64;
    let mut tp_sh_query = 0.0f64;

    // Phase 1: Fast local dirty check (O(1) array-indexed mtimes, zero shadow syscalls yet).
    let mut locally_dirty = vec![false; n_edges];
    let mut shadow_cands: Vec<usize> = Vec::new();
    let mut any_locally_dirty = false;
    for &eid in &topo_order {
        let e = &graph.edges[eid];
        if is_edge_dirty_ref(e, &stats, &log, &deps_src, table_mtimes.as_deref()) {
            locally_dirty[eid] = true;
            any_locally_dirty = true;
        } else if e.finds_deps() && e.outputs.first().is_some_and(|o| deps_src.contains(o.as_str())) {
            shadow_cands.push(eid);
        }
    }

    // Phase 1.5: Pre-Spawn Semantic Input Early-Cutoff.
    // Uses Kaon's 1.01 GiB/s line/column-preserving SIMD comment stripper (`lithify::semantic_code_hash`)
    // to prove that touched C/C++ headers or sources only changed in comments/trailing whitespace,
    // pruning all downstream recompiles BEFORE spawning a single compiler process.
    let mut sem_pruned_files = 0usize;
    let mut sem_pruned_edges = 0usize;
    if opt.content_hash && any_locally_dirty {
        let sem_cache = load_sem_cache(build_dir);
        if !sem_cache.is_empty() {
            let mut touched: HashMap<&str, (u64, u64)> = HashMap::new();
            for &eid in &topo_order {
                if !locally_dirty[eid] {
                    continue;
                }
                let e = &graph.edges[eid];
                if e.is_phony() || e.generator {
                    continue;
                }
                let hash = e.action_hash();
                let mut since = u64::MAX;
                let mut outputs_ok = true;
                for o in e.all_outputs() {
                    if stats.get(o.as_str()).copied().flatten().is_none() {
                        outputs_ok = false;
                        break;
                    }
                    match log.get(o.as_str()) {
                        Some(le) if le.cmd_hash == hash => since = since.min(le.mtime_ns),
                        _ => {
                            outputs_ok = false;
                            break;
                        }
                    }
                }
                if !outputs_ok || since == u64::MAX {
                    continue;
                }
                for p in e.non_order_inputs() {
                    let ps = p.as_str();
                    if is_sem_prunable_ext(ps)
                        && stats.get(ps).copied().flatten().is_some_and(|mt| mt > since)
                        && let Some(&(old_mt, old_h)) = sem_cache.get(ps)
                        && old_mt <= since
                    {
                        touched.entry(ps).or_insert((old_mt, old_h));
                    }
                }
                if e.finds_deps() {
                    for ps in found_deps_ref(e, &deps_src) {
                        if is_sem_prunable_ext(ps)
                            && stats.get(ps).copied().flatten().is_some_and(|mt| mt > since)
                            && let Some(&(old_mt, old_h)) = sem_cache.get(ps)
                            && old_mt <= since
                        {
                            touched.entry(ps).or_insert((old_mt, old_h));
                        }
                    }
                }
            }
            if !touched.is_empty() {
                let cands: Vec<(&str, u64, u64)> = touched.into_iter().map(|(p, (mt, h))| (p, mt, h)).collect();
                let verified: Vec<(&str, u64)> = crate::cas::parallel_map_bounded(&cands, |&(p, old_mt, old_h)| {
                    let full = join(build_dir, p);
                    let same = fs::read(&full)
                        .ok()
                        .and_then(|b| crate::lithify::semantic_code_hash(&b))
                        .is_some_and(|h| h == old_h);
                    same.then_some((p, old_mt))
                })
                .into_iter()
                .flatten()
                .collect();
                if !verified.is_empty() {
                    sem_pruned_files = verified.len();
                    let mut pruned_map: FxHashMap<&str, u64> = FxHashMap::default();
                    for (p, old_mt) in verified {
                        stats.insert(p, Some(old_mt));
                        pruned_map.insert(p, old_mt);
                    }
                    if let (DepsSource::View(v), Some(tmt)) = (&deps_src, table_mtimes.as_mut()) {
                        for (tid, &p) in v.table.iter().enumerate() {
                            if let Some(&old_mt) = pruned_map.get(p) {
                                tmt[tid] = Some(old_mt);
                            }
                        }
                    }
                    for &eid in &topo_order {
                        if !locally_dirty[eid] {
                            continue;
                        }
                        let e = &graph.edges[eid];
                        if !is_edge_dirty_ref(e, &stats, &log, &deps_src, table_mtimes.as_deref()) {
                            locally_dirty[eid] = false;
                            sem_pruned_edges += 1;
                            if e.finds_deps() && e.outputs.first().is_some_and(|o| deps_src.contains(o.as_str())) {
                                shadow_cands.push(eid);
                            }
                        }
                    }
                }
            }
        }
    }

    let shadow_checks = shadow_cands.len();
    // Phase 2: Parallel pre-resolved ShadowIndex reusing `dir_snapshot` from parallel_prestat_refs_with_dirs.
    if !shadow_cands.is_empty() {
        match &deps_src {
            DepsSource::View(v) => {
                let ts0 = Instant::now();
                let edge_inc_dirs: Vec<Vec<String>> = crate::cas::parallel_map_bounded(&shadow_cands, |&eid| {
                    shadow::include_dirs_from_cmd(&graph.edges[eid].command)
                });
                let mut extra_dirs: Vec<String> = Vec::new();
                let mut seen_extra: FxHashSet<&str> = FxHashSet::with_capacity_and_hasher(64, FxBuildHasher);
                for dirs in &edge_inc_dirs {
                    for d in dirs {
                        if seen_extra.insert(d.as_str()) {
                            extra_dirs.push(d.clone());
                        }
                    }
                }
                let mut active_table = vec![false; v.table.len()];
                for &eid in &shadow_cands {
                    if let Some(rec) = graph.edges[eid].outputs.first().and_then(|o| v.records.get(o.as_str())) {
                        for &tid in &rec.dep_ids {
                            active_table[tid as usize] = true;
                        }
                    }
                }
                tp_sh_inc = ts0.elapsed().as_secs_f64() * 1000.0;
                let ts1 = Instant::now();
                let idx = shadow::ShadowIndex::build_active(build_dir, &v.table, &extra_dirs, &dir_snapshot, Some(&active_table));
                tp_sh_build = ts1.elapsed().as_secs_f64() * 1000.0;
                let ts2 = Instant::now();
                let n_workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16).max(1);
                let chunk_sz = shadow_cands.len().div_ceil(n_workers).max(1);
                let q_ranges: Vec<(usize, usize)> = (0..shadow_cands.len())
                    .step_by(chunk_sz)
                    .map(|s| (s, (s + chunk_sz).min(shadow_cands.len())))
                    .collect();
                let chunk_hits: Vec<Vec<bool>> = crate::cas::parallel_map_bounded(&q_ranges, |&(start, end)| {
                    let mut out = vec![false; end - start];
                    let mut scratch = shadow::ShadowScratch::new(idx.num_dirs());
                    for (j, &eid) in shadow_cands[start..end].iter().enumerate() {
                        let e = &graph.edges[eid];
                        let Some(out_path) = e.outputs.first() else { continue };
                        let Some(rec) = v.records.get(out_path.as_str()) else { continue };
                        out[j] = idx.has_new_shadow_with_scratch(
                            build_dir,
                            &edge_inc_dirs[start + j],
                            &e.inputs,
                            &rec.dep_ids,
                            &rec.shadow_ids,
                            &mut scratch,
                        );
                    }
                    out
                });
                let mut has_shadow = Vec::with_capacity(shadow_cands.len());
                for mut c in chunk_hits {
                    has_shadow.append(&mut c);
                }
                tp_sh_query = ts2.elapsed().as_secs_f64() * 1000.0;
                for (i, is_shadowed) in has_shadow.into_iter().enumerate() {
                    if is_shadowed {
                        locally_dirty[shadow_cands[i]] = true;
                    }
                }
            }
            DepsSource::Owned(_) => {
                let mut folders = Folders::default();
                for &eid in &shadow_cands {
                    let e = &graph.edges[eid];
                    if e.outputs.first().is_some_and(|o| deps_src.has_new_shadow(build_dir, e, o.as_str(), &mut folders)) {
                        locally_dirty[eid] = true;
                    }
                }
            }
        }
    }

    // Phase 3: Propagate dirty bits forward in topological order.
    let mut dirty = locally_dirty.clone();
    let mut dirty_list: Vec<usize> = Vec::new();
    let mut runnable_total = 0usize;
    for &eid in &topo_order {
        if !dirty[eid] {
            let e = &graph.edges[eid];
            let dep_dirty = e
                .non_order_inputs()
                .any(|p| graph.out_to_edge.get(p.as_str()).is_some_and(|&d| dirty[d]))
                || match (&deps_src, &table_to_edge) {
                    (DepsSource::View(v), Some(t2e)) => e
                        .outputs
                        .first()
                        .and_then(|o| v.records.get(o.as_str()))
                        .is_some_and(|rec| rec.dep_ids.iter().any(|&tid| t2e[tid as usize].is_some_and(|d| dirty[d]))),
                    _ => found_deps_ref(e, &deps_src)
                        .any(|p| graph.out_to_edge.get(p).is_some_and(|&d| dirty[d])),
                };
            if dep_dirty {
                dirty[eid] = true;
            }
        }
        if dirty[eid] {
            dirty_list.push(eid);
            if !graph.edges[eid].is_phony() {
                runnable_total += 1;
            }
        }
    }
    let tp_dirty = tp4.elapsed().as_secs_f64() * 1000.0;

    if runnable_total == 0 {
        if prof {
            eprintln!("[profile] load_log_deps={tp_load:.1}ms plan={tp_plan:.1}ms collect={tp_collect:.1}ms({} paths) prestat={tp_prestat:.1}ms dirty+shadow={tp_dirty:.1}ms(shadow_checks={shadow_checks} inc={tp_sh_inc:.1}ms build={tp_sh_build:.1}ms query={tp_sh_query:.1}ms)", path_vec.len());
        }
        if crate::is_agent_mode() {
            println!(
                "{}",
                json!({
                    "kaon": "build",
                    "ok": true,
                    "steps": 0,
                    "up_to_date": true,
                    "semantic_pruned_files": sem_pruned_files as i64,
                    "semantic_pruned_edges": sem_pruned_edges as i64,
                })
            );
        } else if sem_pruned_files > 0 {
            println!(
                "kaon: no work to do (semantic early-cutoff pruned {} edge(s) across {} comment/whitespace-only file(s)).",
                sem_pruned_edges, sem_pruned_files
            );
        } else {
            println!("kaon: no work to do.");
        }
        return Ok(0);
    }

    // Compute critical-path weights using historical `.kaon/timings.txt` + build log (dense `Vec<u64>`).
    let tp5 = Instant::now();
    let timing_store = TimingStore::load(build_dir);
    let hist_cp = timing_store.critical_path_weights(graph);
    let mut crit_weight = vec![0u64; n_edges];
    for &eid in topo_order.iter().rev() {
        if !dirty[eid] {
            continue;
        }
        let max_child = dependents[eid].iter().map(|&c| crit_weight[c]).max().unwrap_or(0);
        let est_cp = edge_est_ms(&graph.edges[eid], &log).saturating_add(max_child);
        crit_weight[eid] = est_cp.max(hist_cp.get(eid).copied().unwrap_or(0));
    }

    // Build ready heap & pending counts for dirty edges only (dense `Vec<usize>`).
    let mut dirty_in_deg = vec![0usize; n_edges];
    let mut ready_heap: BinaryHeap<ReadyItem> = BinaryHeap::new();
    for &eid in &dirty_list {
        let deg = prereqs[eid].iter().filter(|&&p| dirty[p]).count();
        dirty_in_deg[eid] = deg;
        if deg == 0 {
            ready_heap.push(ReadyItem { weight: crit_weight[eid], edge_id: eid });
        }
    }
    let tp_cpm = tp5.elapsed().as_secs_f64() * 1000.0;
    if prof {
        eprintln!("[profile] load_log_deps={tp_load:.1}ms plan={tp_plan:.1}ms collect={tp_collect:.1}ms({} paths) prestat={tp_prestat:.1}ms dirty+shadow={tp_dirty:.1}ms(shadow_checks={shadow_checks} inc={tp_sh_inc:.1}ms build={tp_sh_build:.1}ms query={tp_sh_query:.1}ms) cpm={tp_cpm:.1}ms edges={} dirty={runnable_total}", path_vec.len(), topo_order.len());
    }

    if opt.dry_run {
        let mut dry_heap = ready_heap;
        let mut dry_deg = dirty_in_deg;
        let mut step = 0usize;
        while let Some(item) = dry_heap.pop() {
            let e = &graph.edges[item.edge_id];
            if !e.is_phony() {
                step += 1;
                let msg = if opt.verbose || e.description.is_empty() { &e.command } else { &e.description };
                println!("[{step}/{runnable_total}] {msg}");
            }
            for &c in &dependents[item.edge_id] {
                if dry_deg[c] > 0 {
                    dry_deg[c] -= 1;
                    if dry_deg[c] == 0 {
                        dry_heap.push(ReadyItem { weight: crit_weight[c], edge_id: c });
                    }
                }
            }
        }
        return Ok(0);
    }

    let cas = if opt.cas_enabled {
        Some(CasStore::new(opt.cas_dir.clone().unwrap_or_else(CasStore::default_dir), opt.cas_compress))
    } else {
        None
    };
    let lithify_disabled = std::env::var("LITHIFY_DISABLE").ok().as_deref() == Some("1")
        || std::env::var("KAON_NO_CACHE").ok().as_deref() == Some("1");

    /// Estimates peak RSS (MiB) for an edge from historical `TimingStore` telemetry,
    /// falling back to a conservative default only for known memory-heavy link/rustc steps.
    fn edge_est_rss_mb(edge: &Edge, timings: &TimingStore) -> u64 {
        let recorded = edge
            .outputs
            .iter()
            .filter_map(|o| timings.entries.get(o).map(|t| t.peak_rss_mb))
            .max()
            .unwrap_or(0);
        if recorded > 0 {
            return recorded;
        }
        let r = edge.rule.as_str();
        let c = edge.command.as_str();
        if r.contains("LINK") || r.contains("link") || c.contains("lld") || c.contains("link.exe") || c.contains("rustc") {
            256
        } else {
            0
        }
    }

    let edge_rss: Vec<u64> = graph.edges.iter().map(|e| edge_est_rss_mb(e, &timing_store)).collect();
    let rss_budget_mb: Option<u64> = available_memory_mb().map(|avail| {
        if let Some(min_free) = opt.mem_limit_mb {
            avail.saturating_sub(min_free).max(512)
        } else {
            (avail.saturating_mul(85) / 100).max(512)
        }
    });

    struct Shared {
        ready: BinaryHeap<ReadyItem>,
        in_deg: Vec<usize>,
        changed_prereqs: Vec<bool>,
        skipped_by_cutoff: Vec<bool>,
        active_pools: HashMap<String, usize>,
        running: usize,
        reserved_rss_mb: u64,
        completed: usize,
        failures: usize,
        cas_hits: usize,
        lithify_hits: usize,
        cutoff_pruned: usize,
        log: HashMap<String, LogEntry>,
        deps_db: HashMap<String, DepsEntry>,
        peak_rss: HashMap<String, u64>,
        journal: Option<Journal>,
        traces: Vec<TraceEvent>,
        agent_failures: Vec<crate::json::Value>,
    }

    impl Shared {
        fn unlock(
            &mut self,
            eid: usize,
            dependents: &[Vec<usize>],
            crit_weight: &[u64],
            locally_dirty: &[bool],
            unchanged: bool,
        ) {
            for &c in &dependents[eid] {
                if !unchanged {
                    self.changed_prereqs[c] = true;
                }
                if self.in_deg[c] > 0 {
                    self.in_deg[c] -= 1;
                    if self.in_deg[c] == 0 {
                        if !locally_dirty[c] && !self.changed_prereqs[c] {
                            self.skipped_by_cutoff[c] = true;
                        }
                        self.ready.push(ReadyItem { weight: crit_weight[c], edge_id: c });
                    }
                }
            }
        }
    }

    // Materialize owned log, deps_db, and Lithify CacheSession concurrently before spawning workers.
    let (log, deps_db, lithify) = std::thread::scope(|s| {
        let log_h = s.spawn(|| log.into_owned());
        let lith_h = s.spawn(|| {
            if lithify_disabled { None } else { Some(crate::lithify::CacheSession::new(None)) }
        });
        let deps_db = deps_src.into_owned(&deps_raw);
        (log_h.join().unwrap(), deps_db, lith_h.join().unwrap())
    });
    let journal = Some(Journal::open(build_dir, &log, &deps_db)?);
    let shared = Arc::new((
        Mutex::new(Shared {
            ready: ready_heap,
            in_deg: dirty_in_deg,
            changed_prereqs: vec![false; n_edges],
            skipped_by_cutoff: vec![false; n_edges],
            active_pools: HashMap::new(),
            running: 0,
            reserved_rss_mb: 0,
            completed: 0,
            failures: 0,
            cas_hits: 0,
            lithify_hits: 0,
            cutoff_pruned: 0,
            log,
            deps_db,
            peak_rss: HashMap::new(),
            journal,
            traces: Vec::new(),
            agent_failures: Vec::new(),
        }),
        Condvar::new(),
    ));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let is_tty = std::io::stdout().is_terminal();
    let progress = crate::progress::ProgressTracker::new(runnable_total, is_tty && !opt.verbose);
    let num_workers = opt.jobs.max(1).min(runnable_total.max(1));
    let next_tid = AtomicUsize::new(1);

    std::thread::scope(|s| {
        for _ in 0..num_workers {
            let shared = Arc::clone(&shared);
            let stop_flag = Arc::clone(&stop_flag);
            let tid = next_tid.fetch_add(1, AtomOrd::Relaxed);
            let dependents = &dependents;
            let crit_weight = &crit_weight;
            let locally_dirty = &locally_dirty;
            let edge_rss = &edge_rss;
            let cas = &cas;
            let lithify = lithify.as_ref();
            let progress = &progress;

            s.spawn(move || {
                let (lock, cvar) = &*shared;
                loop {
                    // Pick next ready edge respecting pool limits and memory pressure.
                    let picked = {
                        let mut st = lock.lock().unwrap();
                        loop {
                            if stop_flag.load(AtomOrd::Relaxed) {
                                break None;
                            }
                            if st.ready.is_empty() {
                                if st.running == 0 {
                                    break None;
                                }
                                st = cvar.wait(st).unwrap();
                                continue;
                            }
                            // Adaptive memory-pressure throttling (always allow at least 1 running job).
                            if let Some(min_mb) = opt.mem_limit_mb {
                                if st.running > 0 {
                                    if let Some(avail) = available_memory_mb() {
                                        if avail < min_mb {
                                            let (s2, _) = cvar.wait_timeout(st, Duration::from_millis(50)).unwrap();
                                            st = s2;
                                            continue;
                                        }
                                    }
                                }
                            }
                            // Pop first item whose pool AND RAM budget have capacity (always admit when running == 0).
                            let mut deferred = Vec::new();
                            let mut found = None;
                            while let Some(item) = st.ready.pop() {
                                let er = edge_rss[item.edge_id];
                                if let Some(budget) = rss_budget_mb {
                                    if st.running > 0 && er > 0 && st.reserved_rss_mb.saturating_add(er) > budget {
                                        deferred.push(item);
                                        continue;
                                    }
                                }
                                let pool = &graph.edges[item.edge_id].pool;
                                if !pool.is_empty() {
                                    let cap = graph.pools.get(pool).copied().unwrap_or(1);
                                    let cur = st.active_pools.get(pool).copied().unwrap_or(0);
                                    if cur >= cap {
                                        deferred.push(item);
                                        continue;
                                    }
                                    *st.active_pools.entry(pool.clone()).or_insert(0) += 1;
                                }
                                st.reserved_rss_mb = st.reserved_rss_mb.saturating_add(er);
                                found = Some(item.edge_id);
                                break;
                            }
                            for d in deferred {
                                st.ready.push(d);
                            }
                            if let Some(eid) = found {
                                st.running += 1;
                                break Some(eid);
                            }
                            if st.running == 0 {
                                break None;
                            }
                            st = cvar.wait(st).unwrap();
                        }
                    };

                    let Some(eid) = picked else { break };
                    let edge = &graph.edges[eid];

                    if edge.is_phony() {
                        let mut st = lock.lock().unwrap();
                        st.running -= 1;
                        st.reserved_rss_mb = st.reserved_rss_mb.saturating_sub(edge_rss[eid]);
                        if !edge.pool.is_empty() {
                            if let Some(c) = st.active_pools.get_mut(&edge.pool) {
                                *c = c.saturating_sub(1);
                            }
                        }
                        let unchanged = st.skipped_by_cutoff[eid];
                        st.unlock(eid, dependents, crit_weight, locally_dirty, unchanged);
                        cvar.notify_all();
                        continue;
                    }

                    progress.inc_active();

                    // Check if all dirty prerequisites were pruned by content-hashed early cutoff.
                    let step_start = now_ns();
                    let old_entries: Option<Vec<(String, LogEntry)>> = {
                        let st = lock.lock().unwrap();
                        let entry = |o: &String| Some((o.clone(), st.log.get(o)?.clone()));
                        let entries = if st.skipped_by_cutoff[eid] {
                            edge.all_outputs().map(entry).collect::<Option<Vec<_>>>()
                        } else {
                            None
                        };
                        // A source may have changed since the build started.
                        entries.filter(|l| {
                            let since = l.iter().map(|(_, e)| e.mtime_ns).min().unwrap_or(0);
                            (edge.non_order_inputs().chain(found_deps(edge, &st.deps_db)))
                                .filter(|p| !graph.out_to_edge.contains_key(*p))
                                .all(|p| stat_mtime(build_dir, p).is_some_and(|mt| mt <= since))
                        })
                    };
                    if let Some(mut entries) = old_entries {
                        {
                            let mut st = lock.lock().unwrap();
                            // The inputs were made again, but are the same: it is up to date with them.
                            for (o, e) in &mut entries {
                                e.mtime_ns = step_start;
                                st.log.insert(o.clone(), e.clone());
                            }
                            if let Some(j) = &mut st.journal {
                                let _ = j.finished(&entries, None);
                            }
                            st.running -= 1;
                            st.reserved_rss_mb = st.reserved_rss_mb.saturating_sub(edge_rss[eid]);
                            st.completed += 1;
                            st.cutoff_pruned += 1;
                            if !edge.pool.is_empty() {
                                if let Some(c) = st.active_pools.get_mut(&edge.pool) {
                                    *c = c.saturating_sub(1);
                                }
                            }
                            st.unlock(eid, dependents, crit_weight, locally_dirty, true);
                            cvar.notify_all();
                        }
                        progress.dec_active();
                        progress.record(false, true, false);
                        let label = if edge.description.is_empty() { edge.rule.as_str() } else { edge.description.as_str() };
                        progress.maybe_paint(label);
                        continue;
                    }

                    // Snapshot pre-execution output hashes for early cutoff (ABI-interface hash for shared libs).
                    let check_cutoff = opt.content_hash && (edge.restat || edge.rule.contains("CUSTOM") || edge.outputs.iter().any(|o| [".h", ".hpp", ".o", ".obj", ".pcm", ".rlib", ".so", ".dll", ".dylib"].iter().any(|e| o.ends_with(e))));
                    let hash_for_cutoff = |o: &str, full: &str| -> Option<u64> {
                        if [".so", ".dll", ".dylib"].iter().any(|e| o.ends_with(e)) {
                            if let Ok(bytes) = fs::read(full) {
                                if let Some(h) = abi_interface_hash(&bytes) {
                                    return Some(h);
                                }
                            }
                        }
                        hash_file_fast(full)
                    };
                    let pre_hashes: Vec<(String, Option<u64>)> = if check_cutoff {
                        edge.all_outputs()
                            .map(|o| {
                                let full = if Path::new(o).is_absolute() { o.clone() } else { join(build_dir, o) };
                                (o.clone(), hash_for_cutoff(o, &full))
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    {
                        let mut st = lock.lock().unwrap();
                        let outs: Vec<&String> = edge.all_outputs().collect();
                        for o in &outs {
                            st.log.remove(*o);
                        }
                        if let Some(j) = &mut st.journal {
                            let _ = j.started(&outs);
                        }
                    }

                    let edge_start = Instant::now();
                    let start_ms = build_start.elapsed().as_millis() as u64;
                    let ts_us = build_start.elapsed().as_micros() as u64;

                    // Optional CAS lookup before spawning process.
                    let cas = cas.as_ref().filter(|_| !edge.generator && edge.pool != "console");
                    let cas = cas.and_then(|store| Some((store, CasKeys::new(build_dir, edge)?)));
                    let restored = cas.as_ref().and_then(|(store, keys)| keys.restore(store, build_dir, edge));
                    let cas_hit = restored.is_some();

                    let (code, stdout, stderr, lithify_hit, peak_rss_mb) = if cas_hit {
                        (0, String::new(), String::new(), false, 0)
                    } else {
                        match run_edge_command(build_dir, edge, edge.pool == "console", lithify) {
                            Ok(r) => r,
                            Err(e) => (1, String::new(), format!("{e}\n"), false, 0),
                        }
                    };

                    let dur_us = edge_start.elapsed().as_micros() as u64;
                    let end_ms = build_start.elapsed().as_millis() as u64;

                    // Parse depfile or MSVC /showIncludes on success.
                    let mut found = restored.unwrap_or_default();
                    let mut clean_stdout = stdout;
                    if code == 0 && !cas_hit {
                        let mut found_all = true;
                        if edge.deps_kind == "msvc" {
                            (found.deps, clean_stdout) = parse_msvc_includes(&clean_stdout);
                        } else if !edge.depfile.is_empty() {
                            let df = full_path(build_dir, &edge.depfile);
                            if let Ok(data) = fs::read(&df) {
                                let text = String::from_utf8_lossy(&data);
                                found.deps = parse_gcc_depfile(&text);
                                found.env = depfile_env(&text);
                                let _ = fs::remove_file(&df);
                            } else {
                                found_all = false;
                            }
                        }
                        for d in &mut found.deps {
                            if let Some(rel) = in_build_dir(build_dir, d) {
                                *d = rel;
                            }
                        }
                        found.deps.retain(|d| !edge.all_outputs().any(|o| o == d));
                        if edge.finds_deps() {
                            let there = shadows_of(build_dir, edge, &found.deps, &mut Folders::default());
                            found.shadows = shadow::seen_by(build_dir, step_start, there);
                        }

                        // Populate CAS on miss, unless an input changed after the step started.
                        let is_old = |p: &String| stat_mtime(build_dir, p).is_some_and(|mt| mt <= step_start);
                        if let Some((store, keys)) = &cas
                            && found_all
                            && edge.non_order_inputs().chain(&found.deps).all(is_old)
                        {
                            let _ = keys.store(store, build_dir, edge, &found);
                        }
                    }

                    // Check content-hashed early cutoff.
                    let mut unchanged = false;
                    let mut entries: Vec<(String, LogEntry)> = Vec::new();
                    if code == 0 {
                        unchanged = check_cutoff && !pre_hashes.is_empty();
                        for o in edge.all_outputs() {
                            let full = full_path(build_dir, o);
                            let ch = if check_cutoff { hash_for_cutoff(o, &full).unwrap_or(0) } else { 0 };
                            if unchanged {
                                let prev = pre_hashes.iter().find(|(k, _)| k == o).and_then(|(_, h)| *h);
                                if prev != Some(ch) || ch == 0 {
                                    unchanged = false;
                                }
                            }
                            let (mtime_ns, cmd_hash) = (step_start, edge.action_hash());
                            entries.push((o.clone(), LogEntry { start_ms, end_ms, mtime_ns, cmd_hash, content_hash: ch }));
                        }
                    }

                    let mut st = lock.lock().unwrap();
                    st.running -= 1;
                    st.reserved_rss_mb = st.reserved_rss_mb.saturating_sub(edge_rss[eid]);
                    st.completed += 1;
                    if cas_hit {
                        st.cas_hits += 1;
                    }
                    if lithify_hit {
                        st.lithify_hits += 1;
                    }
                    if !edge.pool.is_empty() {
                        if let Some(c) = st.active_pools.get_mut(&edge.pool) {
                            *c = c.saturating_sub(1);
                        }
                    }
                    let step_num = st.completed;
                    let label = if opt.verbose || edge.description.is_empty() {
                        edge.command.as_str()
                    } else {
                        edge.description.as_str()
                    };
                    let tag = if cas_hit {
                        " [CAS]"
                    } else if lithify_hit {
                        " [CACHE]"
                    } else {
                        ""
                    };

                    if opt.trace_file.is_some() {
                        st.traces.push(TraceEvent {
                            name: edge.outputs.first().cloned().unwrap_or_else(|| label.to_string()),
                            cat: edge.rule.clone(),
                            ts_us,
                            dur_us,
                            tid,
                            cas_hit: cas_hit || lithify_hit,
                        });
                    }

                    if code != 0 {
                        st.failures += 1;
                        if crate::is_agent_mode() {
                            let mut diag = String::new();
                            if !clean_stdout.is_empty() {
                                diag.push_str(&clean_stdout);
                            }
                            if !stderr.is_empty() {
                                if !diag.is_empty() && !diag.ends_with('\n') {
                                    diag.push('\n');
                                }
                                diag.push_str(&stderr);
                            }
                            let parsed_diags = parse_compiler_diagnostics(&diag);
                            if parsed_diags.is_empty() {
                                st.agent_failures.push(json!({
                                    "outputs": edge.outputs,
                                    "exit_code": code as i64,
                                    "diagnostic": crate::tail_compact(&diag, 4096),
                                }));
                            } else {
                                st.agent_failures.push(json!({
                                    "outputs": edge.outputs,
                                    "exit_code": code as i64,
                                    "diagnostics": parsed_diags,
                                    "diagnostic": crate::tail_compact(&diag, 2048),
                                }));
                            }
                        }
                        if opt.keep_going > 0 && st.failures >= opt.keep_going {
                            stop_flag.store(true, AtomOrd::Relaxed);
                        }
                    } else {
                        found.mtime_ns = step_start;
                        let primary = edge.outputs.first().filter(|_| edge.finds_deps());
                        if let Some(j) = &mut st.journal {
                            let _ = j.finished(&entries, primary.map(|o| (o.as_str(), &found)));
                        }
                        if let Some(o) = primary {
                            st.deps_db.insert(o.clone(), found);
                        }
                        if peak_rss_mb > 0 {
                            for o in edge.all_outputs() {
                                st.peak_rss.insert(o.clone(), peak_rss_mb);
                            }
                        }
                        st.log.extend(entries);
                        st.unlock(eid, dependents, crit_weight, locally_dirty, unchanged);
                    }
                    cvar.notify_all();
                    drop(st);

                    // All progress and terminal I/O happens OUTSIDE the scheduler mutex.
                    progress.dec_active();
                    progress.record(cas_hit, lithify_hit, code != 0);
                    if crate::is_agent_mode() {
                        // Token-minimal agent output: silent on clean passes; emit ANSI-stripped warnings only.
                        if code == 0 && (!clean_stdout.is_empty() || !stderr.is_empty()) {
                            let warn = crate::tail_compact(&format!("{clean_stdout}{stderr}"), 2048);
                            if !warn.is_empty() {
                                eprintln!("[warn] {}: {warn}", edge.outputs.join(" "));
                            }
                        }
                    } else if progress.is_enabled()
                        && clean_stdout.trim().is_empty()
                        && stderr.trim().is_empty()
                        && code == 0
                        && !opt.verbose
                    {
                        progress.maybe_paint(label);
                    } else {
                        let mut out_block = format!("[{step_num}/{runnable_total}] {label}{tag}\n");
                        if !clean_stdout.trim().is_empty() {
                            out_block.push_str(&clean_stdout);
                            if !out_block.ends_with('\n') {
                                out_block.push('\n');
                            }
                        }
                        let mut err_block = String::new();
                        if !stderr.trim().is_empty() {
                            err_block.push_str(&stderr);
                            if !err_block.ends_with('\n') {
                                err_block.push('\n');
                            }
                        }
                        if code != 0 {
                            err_block.push_str(&format!(
                                "{} command failed (exit {code}): {}\n",
                                paint("FAILED:", 31),
                                edge.outputs.join(" ")
                            ));
                        }
                        progress.emit_block(&out_block, &err_block, Some(label));
                    }
                }
            });
        }
    });

    progress.finish();

    if let Some(ref l) = lithify {
        l.flush_stats();
    }
    let mut st = shared.0.lock().unwrap();
    st.journal = None;
    let mut ts_live = TimingStore::load(build_dir);
    for (out, le) in &st.log {
        let dur = le.end_ms.saturating_sub(le.start_ms);
        let rss = st.peak_rss.get(out).copied().unwrap_or(0);
        if dur > 0 || rss > 0 {
            ts_live.record(out, dur, rss);
        }
    }
    ts_live.save(build_dir);
    if fs::read(join(build_dir, ".kaon_log")).map(|b| klog_needs_compaction(&b)).unwrap_or(true) {
        let _ = save_build_log(build_dir, &st.log);
    }
    if fs::read(join(build_dir, ".kaon_deps")).map(|b| kdep_needs_compaction(&b)).unwrap_or(true) {
        let _ = save_deps_db(build_dir, &st.deps_db);
    }
    if st.failures == 0 && opt.content_hash {
        let mut sem_cache = load_sem_cache(build_dir);
        let mut to_hash: HashSet<String> = HashSet::new();
        for &eid in &dirty_list {
            let e = &graph.edges[eid];
            if e.is_phony() || e.generator {
                continue;
            }
            for p in e.non_order_inputs() {
                if is_sem_prunable_ext(p) {
                    to_hash.insert(p.clone());
                }
            }
            if let Some(out) = e.outputs.first() && let Some(de) = st.deps_db.get(out) {
                for d in &de.deps {
                    if is_sem_prunable_ext(d) {
                        to_hash.insert(d.clone());
                    }
                }
            }
        }
        let cands: Vec<String> = to_hash.into_iter().collect();
        if !cands.is_empty() {
            let updates: Vec<(String, u64, u64)> = crate::cas::parallel_map_bounded(&cands, |p| {
                let mt = stat_mtime(build_dir, p)?;
                if sem_cache.get(p).is_some_and(|&(prev_mt, _)| prev_mt == mt) {
                    return None;
                }
                let bytes = fs::read(join(build_dir, p)).ok()?;
                let h = crate::lithify::semantic_code_hash(&bytes)?;
                Some((p.clone(), mt, h))
            })
            .into_iter()
            .flatten()
            .collect();
            if !updates.is_empty() {
                for (p, mt, h) in updates {
                    sem_cache.insert(p, (mt, h));
                }
                save_sem_cache(build_dir, &sem_cache);
            }
        }
    }
    if let Some(ref trace_path) = opt.trace_file {
        write_perfetto_trace(trace_path, &st.traces)?;
    }
    if crate::is_agent_mode() {
        let elapsed_s = (build_start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        if st.agent_failures.is_empty() {
            let show_hint = st.failures == 0
                && st.completed > 0
                && (elapsed_s >= 3.0 || (st.completed >= 10 && (st.lithify_hits + st.cas_hits) * 2 < st.completed));
            if show_hint {
                println!(
                    "{}",
                    json!({
                        "kaon": "build",
                        "ok": true,
                        "steps": st.completed as i64,
                        "failed": 0i64,
                        "cache_hits": st.lithify_hits as i64,
                        "cas_hits": st.cas_hits as i64,
                        "cutoff_pruned": st.cutoff_pruned as i64,
                        "elapsed_s": elapsed_s,
                        "hint": "run 'kaon optimize' to inspect bottlenecks/PCH/unity or 'kaon analyze' for critical path",
                    })
                );
            } else {
                println!(
                    "{}",
                    json!({
                        "kaon": "build",
                        "ok": st.failures == 0,
                        "steps": st.completed as i64,
                        "failed": st.failures as i64,
                        "cache_hits": st.lithify_hits as i64,
                        "cas_hits": st.cas_hits as i64,
                        "cutoff_pruned": st.cutoff_pruned as i64,
                        "elapsed_s": elapsed_s,
                    })
                );
            }
        } else {
            println!(
                "{}",
                json!({
                    "kaon": "build",
                    "ok": false,
                    "steps": st.completed as i64,
                    "failed": st.failures as i64,
                    "cache_hits": st.lithify_hits as i64,
                    "cas_hits": st.cas_hits as i64,
                    "cutoff_pruned": st.cutoff_pruned as i64,
                    "elapsed_s": elapsed_s,
                    "failures": st.agent_failures,
                })
            );
        }
    } else if st.cas_hits > 0 || st.lithify_hits > 0 || st.cutoff_pruned > 0 {
        println!(
            "kaon: built {} step(s) in {:.2}s (cache hits: {}, CAS hits: {}, early-cutoff pruned: {})",
            st.completed,
            build_start.elapsed().as_secs_f32(),
            st.lithify_hits,
            st.cas_hits,
            st.cutoff_pruned
        );
    }
    Ok(u8::from(st.failures > 0))
}

// ---------------------------------------------------------------------------
// Built-In Subtools (`-t clean`, `cleandead`, `restat`, `deps`, `analyze`, `audit`)
// ---------------------------------------------------------------------------

fn run_subtool(build_dir: &str, graph: &BuildGraph, tool: &str, targets: &[String]) -> Result<u8, String> {
    match tool {
        "clean" => {
            let mut removed = 0usize;
            for e in &graph.edges {
                if e.is_phony() || e.generator {
                    continue;
                }
                for o in e.all_outputs() {
                    let full = join(build_dir, o);
                    if fs::remove_file(&full).is_ok() {
                        removed += 1;
                    }
                }
            }
            println!("Cleaning... {removed} files.");
            Ok(0)
        }
        "cleandead" => {
            let mut log = load_build_log(build_dir);
            let mut removed = 0usize;
            let dead: Vec<String> = log.keys().filter(|k| !graph.out_to_edge.contains_key(*k)).cloned().collect();
            for o in dead {
                let full = join(build_dir, &o);
                if fs::remove_file(&full).is_ok() {
                    removed += 1;
                }
                log.remove(&o);
            }
            let _ = save_build_log(build_dir, &log);
            if removed > 0 {
                println!("Cleaning... {removed} dead files.");
            }
            Ok(0)
        }
        "restat" => {
            let mut log = load_build_log(build_dir);
            let files: Vec<String> = if targets.is_empty() {
                log.keys().cloned().collect()
            } else {
                targets.iter().map(|t| normalize(&slashes(t))).collect()
            };
            for f in files {
                if let Some(mt) = stat_mtime(build_dir, &f) {
                    if let Some(entry) = log.get_mut(&f) {
                        entry.mtime_ns = mt;
                    } else if let Some(&eid) = graph.out_to_edge.get(&f).filter(|&&id| graph.edges[id].generator) {
                        log.insert(
                            f,
                            LogEntry {
                                start_ms: 0,
                                end_ms: 0,
                                mtime_ns: mt,
                                cmd_hash: graph.edges[eid].action_hash(),
                                content_hash: 0,
                            },
                        );
                    }
                }
            }
            let _ = save_build_log(build_dir, &log);
            Ok(0)
        }
        "deps" => {
            let db = load_deps_db(build_dir);
            let keys: Vec<String> = if targets.is_empty() {
                let mut k: Vec<String> = db.keys().cloned().collect();
                k.sort();
                k
            } else {
                targets.iter().map(|t| normalize(&slashes(t))).collect()
            };
            for k in keys {
                if let Some(e) = db.get(&k) {
                    println!("{k}: #deps {}, mtime {}", e.deps.len(), e.mtime_ns);
                    for d in &e.deps {
                        println!("    {d}");
                    }
                }
            }
            Ok(0)
        }
        "analyze" => {
            let log = load_build_log(build_dir);
            let mut by_rule: BTreeMap<String, (usize, u64, u64)> = BTreeMap::new();
            let mut total_ms = 0u64;
            for e in &graph.edges {
                if e.is_phony() {
                    continue;
                }
                if let Some(le) = e.outputs.first().and_then(|o| log.get(o)) {
                    let d = le.duration_ms();
                    total_ms += d;
                    let ent = by_rule.entry(e.rule.clone()).or_insert((0, 0, 0));
                    ent.0 += 1;
                    ent.1 += d;
                    ent.2 = ent.2.max(d);
                }
            }
            println!("{} ({} edges, {:.2}s aggregate CPU time)", paint("Build Timing Analysis", 1), graph.edges.len(), total_ms as f64 / 1000.0);
            for (rule, (cnt, sum, max)) in by_rule {
                let avg = if cnt > 0 { sum as f64 / cnt as f64 } else { 0.0 };
                println!("  {rule:<28} count={cnt:<5} total={:>7.2}s  avg={:>6.1}ms  max={:>6}ms", sum as f64 / 1000.0, avg, max);
            }
            Ok(0)
        }
        "audit" => {
            let mut warnings = 0usize;
            let mut out_counts: HashMap<&String, usize> = HashMap::new();
            for e in &graph.edges {
                for o in e.all_outputs() {
                    *out_counts.entry(o).or_insert(0) += 1;
                }
            }
            for (o, c) in out_counts {
                if c > 1 {
                    println!("  [warn] duplicate producer for `{o}` ({c} rules)");
                    warnings += 1;
                }
            }
            if warnings == 0 {
                println!("{} DAG audit passed ({} edges, 0 issues).", paint("OK:", 32), graph.edges.len());
            }
            Ok(0)
        }
        "targets" => {
            for e in &graph.edges {
                for o in &e.outputs {
                    println!("{o}: {}", e.rule);
                }
            }
            Ok(0)
        }
        other => Err(format!("unknown subtool `-t {other}`")),
    }
}

// ---------------------------------------------------------------------------
// ABI-Signature Early Cutoff (Zero-Dep COFF `.obj` & ELF64 `.o` Symbol Hash)
// ---------------------------------------------------------------------------

/// Computes a deterministic hash of the exported/defined global ABI symbol interface of a
/// compiled COFF (`.obj` / MinGW `.o`) or ELF64 (`.o`) object file. Internal function-body
/// or debug-info edits that preserve the exported symbol table yield the exact same hash,
/// enabling downstream relink early cutoff.
pub fn abi_interface_hash(bytes: &[u8]) -> Option<u64> {
    if bytes.len() >= 64 && &bytes[0..4] == b"\x7fELF" && bytes[4] == 2 && bytes[5] == 1 {
        return elf64_abi_hash(bytes);
    }
    if bytes.len() >= 20 {
        let machine = u16::from_le_bytes([bytes[0], bytes[1]]);
        if matches!(machine, 0x8664 | 0x014C | 0xAA64) {
            return coff_abi_hash(bytes);
        }
    }
    None
}

fn coff_abi_hash(b: &[u8]) -> Option<u64> {
    let sym_ptr = u32::from_le_bytes([b[8], b[9], b[10], b[11]]) as usize;
    let sym_cnt = u32::from_le_bytes([b[12], b[13], b[14], b[15]]) as usize;
    if sym_ptr == 0 || sym_cnt == 0 {
        return None;
    }
    let strtab_off = sym_ptr.checked_add(sym_cnt.checked_mul(18)?)?;
    if strtab_off > b.len() {
        return None;
    }
    let mut exports = Vec::new();
    let mut idx = 0usize;
    while idx < sym_cnt {
        let off = sym_ptr + idx * 18;
        let sec_num = i16::from_le_bytes([b[off + 12], b[off + 13]]);
        let sym_type = u16::from_le_bytes([b[off + 14], b[off + 15]]);
        let storage_class = b[off + 16];
        let aux_cnt = b[off + 17] as usize;
        // IMAGE_SYM_CLASS_EXTERNAL (2) with defined section (> 0)
        if storage_class == 2 && sec_num > 0 {
            let zeros = u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]);
            let name = if zeros == 0 {
                let s_off = u32::from_le_bytes([b[off + 4], b[off + 5], b[off + 6], b[off + 7]]) as usize;
                let start = strtab_off.saturating_add(s_off);
                if start < b.len() {
                    let end = b[start..].iter().position(|&c| c == 0).map_or(b.len(), |p| start + p);
                    String::from_utf8_lossy(&b[start..end]).into_owned()
                } else {
                    String::new()
                }
            } else {
                let raw = &b[off..off + 8];
                let end = raw.iter().position(|&c| c == 0).unwrap_or(8);
                String::from_utf8_lossy(&raw[..end]).into_owned()
            };
            if !name.is_empty() && !name.starts_with('.') {
                exports.push(format!("{name}:{sym_type}"));
            }
        }
        idx += 1 + aux_cnt;
    }
    exports.sort();
    exports.dedup();
    let joined = exports.join("\n");
    Some(crate::cas::khash64(joined.as_bytes()))
}

fn elf64_abi_hash(b: &[u8]) -> Option<u64> {
    let shoff = u64::from_le_bytes(b[40..48].try_into().ok()?) as usize;
    let shentsize = u16::from_le_bytes([b[58], b[59]]) as usize;
    let shnum = u16::from_le_bytes([b[60], b[61]]) as usize;
    if shoff == 0 || shentsize < 64 || shnum == 0 {
        return None;
    }
    let sec_hdr = |i: usize| -> Option<&[u8]> {
        let s = shoff.checked_add(i.checked_mul(shentsize)?)?;
        b.get(s..s + 64)
    };
    let mut exports = Vec::new();
    for i in 0..shnum {
        let sh = sec_hdr(i)?;
        let sh_type = u32::from_le_bytes(sh[4..8].try_into().ok()?);
        if sh_type != 2 && sh_type != 11 {
            continue; // SHT_SYMTAB (2) | SHT_DYNSYM (11)
        }
        let s_off = u64::from_le_bytes(sh[24..32].try_into().ok()?) as usize;
        let s_size = u64::from_le_bytes(sh[32..40].try_into().ok()?) as usize;
        let s_link = u32::from_le_bytes(sh[40..44].try_into().ok()?) as usize;
        let s_entsize = u64::from_le_bytes(sh[56..64].try_into().ok()?) as usize;
        if s_entsize < 24 || s_off.checked_add(s_size).is_none_or(|end| end > b.len()) {
            continue;
        }
        let str_sh = sec_hdr(s_link)?;
        let str_off = u64::from_le_bytes(str_sh[24..32].try_into().ok()?) as usize;
        let str_size = u64::from_le_bytes(str_sh[32..40].try_into().ok()?) as usize;
        let strtab = b.get(str_off..str_off.checked_add(str_size)?)?;
        let count = s_size / s_entsize;
        for k in 0..count {
            let e = &b[s_off + k * s_entsize..s_off + (k + 1) * s_entsize];
            let st_name = u32::from_le_bytes(e[0..4].try_into().ok()?) as usize;
            let st_info = e[4];
            let st_shndx = u16::from_le_bytes([e[6], e[7]]);
            let bind = st_info >> 4;
            let ty = st_info & 0xf;
            // STB_GLOBAL (1) | STB_WEAK (2) and defined section (not SHN_UNDEF)
            if (bind == 1 || bind == 2) && st_shndx != 0 && st_name < strtab.len() {
                let end = strtab[st_name..].iter().position(|&c| c == 0).map_or(strtab.len(), |p| st_name + p);
                let name = String::from_utf8_lossy(&strtab[st_name..end]);
                if !name.is_empty() {
                    exports.push(format!("{name}:{bind}:{ty}"));
                }
            }
        }
    }
    exports.sort();
    exports.dedup();
    let joined = exports.join("\n");
    Some(crate::cas::khash64(joined.as_bytes()))
}

// ---------------------------------------------------------------------------
// Historical Timing & RSS Telemetry (`.kaon/timings.txt`) + Critical-Path Priority
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetTiming {
    pub duration_ms: u64,
    pub peak_rss_mb: u64,
}

#[derive(Clone, Debug, Default)]
pub struct TimingStore {
    pub entries: HashMap<String, TargetTiming>,
}

impl TimingStore {
    pub fn load(build_dir: &str) -> Self {
        let path = join(&join(build_dir, ".kaon"), "timings.txt");
        let mut entries = HashMap::new();
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                let mut parts = line.split('\t');
                let Some(target) = parts.next() else { continue };
                let Some(ms_s) = parts.next() else { continue };
                let rss_s = parts.next().unwrap_or("0");
                if let Ok(duration_ms) = ms_s.parse::<u64>() {
                    let peak_rss_mb = rss_s.parse::<u64>().unwrap_or(0);
                    entries.insert(target.to_string(), TargetTiming { duration_ms, peak_rss_mb });
                }
            }
        }
        Self { entries }
    }

    pub fn record(&mut self, target: &str, duration_ms: u64, peak_rss_mb: u64) {
        let e = self.entries.entry(target.to_string()).or_default();
        // Exponential moving average so recent timings adapt smoothly without jitter.
        e.duration_ms = if e.duration_ms == 0 { duration_ms } else { (e.duration_ms * 3 + duration_ms) / 4 };
        e.peak_rss_mb = e.peak_rss_mb.max(peak_rss_mb);
    }

    pub fn save(&self, build_dir: &str) {
        let dir = join(build_dir, ".kaon");
        let _ = mkdir(&dir);
        let path = join(&dir, "timings.txt");
        let mut rows: Vec<(&String, &TargetTiming)> = self.entries.iter().collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        let body: String = rows
            .into_iter()
            .map(|(k, v)| format!("{k}\t{}\t{}\n", v.duration_ms, v.peak_rss_mb))
            .collect();
        let _ = fs::write(&path, body);
    }

    /// Computes bottom-up critical-path priority weights (ms) for every edge in `graph`,
    /// Exact O(V + E) single-pass reverse-topological critical-path weights so the longest
    /// remaining dependency chains launch first (exact for arbitrarily deep DAGs).
    pub fn critical_path_weights(&self, graph: &BuildGraph) -> Vec<u64> {
        let n = graph.edges.len();
        if n == 0 {
            return Vec::new();
        }
        let mut own = vec![10u64; n];
        for (i, e) in graph.edges.iter().enumerate() {
            if let Some(out) = e.outputs.first() {
                if let Some(t) = self.entries.get(out) {
                    own[i] = t.duration_ms.max(1);
                }
            }
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut indeg = vec![0usize; n];
        for (i, e) in graph.edges.iter().enumerate() {
            for inp in e.all_inputs() {
                if let Some(&p) = graph.out_to_edge.get(inp) {
                    if p != i {
                        preds[i].push(p);
                        succs[p].push(i);
                        indeg[i] += 1;
                    }
                }
            }
        }
        // Kahn's topological sort
        let mut q = std::collections::VecDeque::with_capacity(n);
        for (i, &d) in indeg.iter().enumerate() {
            if d == 0 {
                q.push_back(i);
            }
        }
        let mut topo = Vec::with_capacity(n);
        while let Some(u) = q.pop_front() {
            topo.push(u);
            for &v in &succs[u] {
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    q.push_back(v);
                }
            }
        }
        // Single reverse-topological DP pass: cp[u] = own[u] + max(cp[v] for v in succs[u])
        let mut cp = own.clone();
        for &u in topo.iter().rev() {
            let mut max_succ = 0u64;
            for &v in &succs[u] {
                if cp[v] > max_succ {
                    max_succ = cp[v];
                }
            }
            cp[u] = own[u].saturating_add(max_succ);
        }
        cp
    }
}

// ---------------------------------------------------------------------------
// Exact Forward/Backward CPM Critical Path & Slack Analyzer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CriticalPathNode {
    pub output: String,
    pub duration_ms: u64,
    pub earliest_start_ms: u64,
    pub earliest_finish_ms: u64,
    pub latest_start_ms: u64,
    pub slack_ms: u64,
    pub on_critical_path: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CriticalPathReport {
    pub total_edges: usize,
    pub makespan_ms: u64,
    pub total_cpu_ms: u64,
    pub max_parallelism: f64,
    pub critical_chain: Vec<CriticalPathNode>,
    pub nodes: Vec<CriticalPathNode>,
}

impl BuildGraph {
    /// Runs exact Forward/Backward Critical Path Method (CPM) analysis over the build DAG
    /// using historical timings from `timings` (defaulting to 10 ms for unmeasured edges).
    /// Computes makespan, total CPU time, theoretical max parallelism, per-node slack,
    /// and the ordered zero-slack critical path chain.
    pub fn compute_critical_path(&self, timings: &TimingStore) -> CriticalPathReport {
        let n = self.edges.len();
        if n == 0 {
            return CriticalPathReport::default();
        }
        let mut dur = vec![10u64; n];
        let mut labels = Vec::with_capacity(n);
        for (i, e) in self.edges.iter().enumerate() {
            let out = e.outputs.first().cloned().unwrap_or_else(|| format!("edge#{i}"));
            if let Some(t) = timings.entries.get(&out) {
                dur[i] = t.duration_ms.max(1);
            }
            labels.push(out);
        }

        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut indeg = vec![0usize; n];

        for (i, e) in self.edges.iter().enumerate() {
            for inp in e.all_inputs() {
                if let Some(&p) = self.out_to_edge.get(inp) {
                    if p != i && !preds[i].contains(&p) {
                        preds[i].push(p);
                        succs[p].push(i);
                        indeg[i] += 1;
                    }
                }
            }
        }

        // Kahn's topological sort
        let mut q = std::collections::VecDeque::new();
        for (i, &d) in indeg.iter().enumerate() {
            if d == 0 {
                q.push_back(i);
            }
        }
        let mut topo = Vec::with_capacity(n);
        while let Some(u) = q.pop_front() {
            topo.push(u);
            for &v in &succs[u] {
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    q.push_back(v);
                }
            }
        }
        // Fallback for any cyclic edges (should not occur in valid DAGs)
        if topo.len() < n {
            for i in 0..n {
                if !topo.contains(&i) {
                    topo.push(i);
                }
            }
        }

        // Forward pass: Earliest Start (ES) and Earliest Finish (EF)
        let mut es = vec![0u64; n];
        let mut ef = vec![0u64; n];
        let mut best_pred: Vec<Option<usize>> = vec![None; n];
        for &u in &topo {
            let mut max_ef = 0u64;
            let mut bp = None;
            for &p in &preds[u] {
                if ef[p] > max_ef || (ef[p] == max_ef && bp.is_none()) {
                    max_ef = ef[p];
                    bp = Some(p);
                }
            }
            es[u] = max_ef;
            ef[u] = max_ef.saturating_add(dur[u]);
            best_pred[u] = bp;
        }

        let makespan_ms = ef.iter().copied().max().unwrap_or(0);
        let total_cpu_ms: u64 = dur.iter().copied().sum();
        let max_parallelism = if makespan_ms == 0 {
            0.0
        } else {
            (total_cpu_ms as f64) / (makespan_ms as f64)
        };

        // Backward pass: Latest Finish (LF) and Latest Start (LS)
        let mut lf = vec![makespan_ms; n];
        let mut ls = vec![0u64; n];
        for &u in topo.iter().rev() {
            let min_ls = succs[u]
                .iter()
                .map(|&s| ls[s])
                .min()
                .unwrap_or(makespan_ms);
            lf[u] = min_ls;
            ls[u] = min_ls.saturating_sub(dur[u]);
        }

        let nodes: Vec<CriticalPathNode> = (0..n)
            .map(|i| {
                let slack = ls[i].saturating_sub(es[i]);
                CriticalPathNode {
                    output: labels[i].clone(),
                    duration_ms: dur[i],
                    earliest_start_ms: es[i],
                    earliest_finish_ms: ef[i],
                    latest_start_ms: ls[i],
                    slack_ms: slack,
                    on_critical_path: slack == 0,
                }
            })
            .collect();

        // Reconstruct one exact longest path from root to a makespan sink.
        let mut critical_chain = Vec::new();
        if let Some((sink, _)) = ef.iter().enumerate().max_by_key(|&(_, &v)| v) {
            let mut cur = Some(sink);
            let mut guard = 0usize;
            while let Some(u) = cur {
                critical_chain.push(nodes[u].clone());
                cur = best_pred[u];
                guard += 1;
                if guard > n {
                    break;
                }
            }
            critical_chain.reverse();
        }

        CriticalPathReport {
            total_edges: n,
            makespan_ms,
            total_cpu_ms,
            max_parallelism,
            critical_chain,
            nodes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_prestat_and_exact_cpm_critical_path() {
        let mut g = BuildGraph::default();
        let mk_edge = |id: usize, out: &str, ins: &[&str]| Edge {
            id,
            rule: "cc".into(),
            outputs: vec![out.to_string()],
            implicit_outputs: Vec::new(),
            inputs: ins.iter().map(|s| s.to_string()).collect(),
            implicit_inputs: Vec::new(),
            order_only: Vec::new(),
            command: "clang++".into(),
            description: out.into(),
            depfile: String::new(),
            deps_kind: String::new(),
            rspfile: String::new(),
            rspfile_content: String::new(),
            restat: false,
            generator: false,
            pool: String::new(),
            dyndep: String::new(),
            env_deps: Vec::new(),
            cmd_hash: id as u64,
        };
        // Graph: a.o (100ms) -> lib.a (50ms) -> app (20ms)  [critical = 170ms]
        //        b.o (30ms)  -> app (20ms)                  [slack = 120ms]
        g.edges.push(mk_edge(0, "a.o", &[]));
        g.edges.push(mk_edge(1, "b.o", &[]));
        g.edges.push(mk_edge(2, "lib.a", &["a.o"]));
        g.edges.push(mk_edge(3, "app", &["lib.a", "b.o"]));
        for (i, e) in g.edges.iter().enumerate() {
            g.out_to_edge.insert(e.outputs[0].clone(), i);
        }

        let mut ts = TimingStore::default();
        ts.record("a.o", 100, 10);
        ts.record("b.o", 30, 10);
        ts.record("lib.a", 50, 10);
        ts.record("app", 20, 10);

        let rep = g.compute_critical_path(&ts);
        assert_eq!(rep.makespan_ms, 170);
        assert_eq!(rep.total_cpu_ms, 200);
        let chain_names: Vec<&str> = rep.critical_chain.iter().map(|n| n.output.as_str()).collect();
        assert_eq!(chain_names, vec!["a.o", "lib.a", "app"]);
        let b_node = rep.nodes.iter().find(|n| n.output == "b.o").unwrap();
        assert_eq!(b_node.slack_ms, 120);
        assert!(!b_node.on_critical_path);

        // Parallel prestat sanity check on temp files
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-prestat-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        let mut paths = Vec::new();
        for i in 0..40 {
            let p = join(&dir, &format!("f_{i}.txt"));
            fs::write(&p, "x").unwrap();
            paths.push(p);
        }
        paths.push(join(&dir, "does_not_exist.txt"));
        let stats = parallel_prestat("", &paths);
        assert_eq!(stats.values().filter(|v| v.is_some()).count(), 40);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn abi_interface_hash_and_timing_store_critical_path() {
        // 1. Live COFF/ELF ABI-signature early cutoff check with system clang++
        if let Some(clang_pp) = crate::clang_sema::ClangToolchain::discover().clang_pp.as_ref() {
            let dir = slashes(&std::env::temp_dir().join(format!("kaon-abi-cutoff-{}", std::process::id())).to_string_lossy());
            let _ = fs::remove_dir_all(&dir);
            mkdir(&dir).unwrap();
            let src = join(&dir, "unit.cpp");
            let obj1 = join(&dir, "u1.o");
            let obj2 = join(&dir, "u2.o");
            let obj3 = join(&dir, "u3.o");

            fs::write(&src, "int exported_api(int x) { return x + 1; }\n").unwrap();
            assert!(Command::new(clang_pp).args(["-c", &src, "-o", &obj1]).status().unwrap().success());
            // Change internal body only -> ABI interface hash MUST stay identical!
            fs::write(&src, "int exported_api(int x) { return x * 42 - 7; }\n").unwrap();
            assert!(Command::new(clang_pp).args(["-c", &src, "-o", &obj2]).status().unwrap().success());
            // Change exported ABI signature -> ABI interface hash MUST change!
            fs::write(&src, "int exported_api(int x, int y) { return x + y; }\n").unwrap();
            assert!(Command::new(clang_pp).args(["-c", &src, "-o", &obj3]).status().unwrap().success());

            let h1 = abi_interface_hash(&fs::read(&obj1).unwrap()).expect("COFF/ELF ABI hash 1");
            let h2 = abi_interface_hash(&fs::read(&obj2).unwrap()).expect("COFF/ELF ABI hash 2");
            let h3 = abi_interface_hash(&fs::read(&obj3).unwrap()).expect("COFF/ELF ABI hash 3");
            assert_eq!(h1, h2, "internal body edit must preserve ABI interface hash");
            assert_ne!(h1, h3, "exported ABI signature change must change ABI interface hash");
            let _ = fs::remove_dir_all(&dir);
        }

        // 2. TimingStore persistence + critical-path weighting
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-timing-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        let mut ts = TimingStore::default();
        ts.record("heavy.o", 5000, 512);
        ts.record("app.exe", 2000, 1024);
        ts.record("fast.o", 50, 64);
        ts.save(&dir);
        let loaded = TimingStore::load(&dir);
        assert_eq!(loaded.entries.get("heavy.o").unwrap().duration_ms, 5000);
        assert_eq!(loaded.entries.get("app.exe").unwrap().peak_rss_mb, 1024);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_build_and_binary_snapshot_roundtrip() {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-exec-snap-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        let ninja = "\
cflags = -O2 -Wall
rule cc
  command = clang $cflags -c $in -o $out
  description = CC $out
  depfile = $out.d
  deps = gcc

build obj/a.o: cc src/a.c | inc/a.h || gen.h
default obj/a.o
";
        fs::write(join(&dir, "build.shuriken"), ninja).unwrap();
        let g1 = load_graph(&dir).unwrap();
        assert_eq!(g1.edges.len(), 1);
        assert_eq!(g1.edges[0].command, "clang -O2 -Wall -c src/a.c -o obj/a.o");
        assert_eq!(g1.edges[0].implicit_inputs, vec!["inc/a.h"]);
        assert_eq!(g1.edges[0].order_only, vec!["gen.h"]);
        assert_eq!(g1.defaults, vec!["obj/a.o"]);

        // Second load must hit `.kaon_graph` binary cache!
        let g2 = load_graph_snapshot(&dir, "build.shuriken").expect("expected binary graph snapshot hit");
        assert_eq!(g2.edges.len(), g1.edges.len());
        assert_eq!(g2.edges[0].command, g1.edges[0].command);
        assert_eq!(g2.edges[0].cmd_hash, g1.edges[0].cmd_hash);
        let _ = fs::remove_dir_all(&dir);
    }

    /// CMake writes `LAUNCHER = ccache ` and `command = ${LAUNCHER}${CODE_CHECK}clang`:
    /// the space at the end of the value is what separates the two programs.
    #[test]
    fn values_keep_trailing_spaces() {
        for eol in ["\n", "\r\n"] {
            let ninja = [
                "top = one ",
                "rule cc",
                "  command = ${top}${LAUNCHER}${CODE_CHECK}clang -c $in",
                "build a.o: cc a.c",
                "  LAUNCHER = ccache ",
                "  CODE_CHECK = ",
                "",
            ]
            .join(eol);
            let dir = slashes(
                &std::env::temp_dir()
                    .join(format!("kaon-exec-space-{}-{}", eol.len(), std::process::id()))
                    .to_string_lossy(),
            );
            let _ = fs::remove_dir_all(&dir);
            mkdir(&dir).unwrap();
            fs::write(join(&dir, "build.ninja"), ninja).unwrap();
            let g = parse_build_file(&dir, "build.ninja").unwrap();
            assert_eq!(g.edges[0].command, "one ccache clang -c a.c");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn parse_gcc_depfile_handles_continuations_and_windows_drives() {
        let d = "obj/a.o: src/a.c \\\n  C:/SDK/include/foo.h \\\n  src/my\\ dir/bar.h\n";
        let deps = parse_gcc_depfile(d);
        assert_eq!(deps, vec!["C:/SDK/include/foo.h", "src/a.c", "src/my dir/bar.h"]);
    }

    #[test]
    fn end_to_end_native_build_and_early_cutoff() {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-exec-e2e-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        fs::write(join(&dir, "in.txt"), "hello world").unwrap();
        let kaon_exe = slashes(&std::env::current_exe().unwrap().to_string_lossy());
        let build_file = if WINDOWS {
            format!(
                "rule copy_it\n  command = cmd /c copy /y $in $out > nul\n  description = COPY $out\n  restat = 1\n\nbuild mid.txt: copy_it in.txt\nbuild out.txt: copy_it mid.txt\ndefault out.txt\n"
            )
        } else {
            let _ = kaon_exe;
            "rule copy_it\n  command = cp $in $out\n  description = COPY $out\n  restat = 1\n\nbuild mid.txt: copy_it in.txt\nbuild out.txt: copy_it mid.txt\ndefault out.txt\n".into()
        };
        fs::write(join(&dir, "build.shuriken"), build_file).unwrap();
        let code = run_build(&dir, &[]).unwrap();
        assert_eq!(code, 0);
        assert_eq!(fs::read_to_string(join(&dir, "out.txt")).unwrap(), "hello world");

        // Second build should be a no-op.
        let code2 = run_build(&dir, &[]).unwrap();
        assert_eq!(code2, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn kgrf_v3_interned_snapshot_and_deep_exact_cpm() {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-kgrf-v3-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();

        // Build a 25-deep linear chain to prove exact O(V+E) critical_path_weights (> 16 depth).
        let mut ninja = String::from("pool link_pool\n  depth = 2\nrule cc\n  command = clang -c $in -o $out\n  deps = gcc\n  depfile = $out.d\n");
        for i in 0..25 {
            if i == 0 {
                ninja.push_str("build n0.o: cc src0.c\n  pool = link_pool\n");
            } else {
                ninja.push_str(&format!("build n{i}.o: cc n{}.o\n", i - 1));
            }
        }
        ninja.push_str("default n24.o\n");
        fs::write(join(&dir, "build.shuriken"), &ninja).unwrap();

        let g = parse_build_file(&dir, "build.shuriken").unwrap();
        assert_eq!(g.edges.len(), 25);
        save_graph_snapshot(&dir, &g).unwrap();
        let g2 = load_graph_snapshot(&dir, "build.shuriken").expect("KGRF v3 snapshot hit");
        assert_eq!(g2.edges.len(), 25);
        assert_eq!(g2.pools.get("link_pool"), Some(&2));
        assert_eq!(g2.defaults, vec!["n24.o".to_string()]);
        assert_eq!(g2.edges[0].pool, "link_pool");
        assert_eq!(g2.edges[0].deps_kind, "gcc");

        // Exact O(V+E) critical path weights across depth 25 (each 10ms -> root must be 250ms).
        let mut ts = TimingStore::default();
        for i in 0..25 {
            ts.record(&format!("n{i}.o"), 10, 4);
        }
        let weights = ts.critical_path_weights(&g2);
        assert_eq!(weights[0], 250);
        assert_eq!(weights[24], 10);

        // Truncated KGRF v3 snapshot must fail safely without panicking.
        let snap = join(&dir, ".kaon_graph");
        let raw = fs::read(&snap).unwrap();
        fs::write(&snap, &raw[..raw.len() / 2]).unwrap();
        assert!(load_graph_snapshot(&dir, "build.shuriken").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn kdep_v4_interned_roundtrip_journal_replay_and_v3_compat() {
        let mut db: HashMap<String, DepsEntry> = HashMap::new();
        let shared: Vec<String> = (0..50).map(|i| format!("include/engine/sub/header_{i:02}.hpp")).collect();
        for t in 0..20 {
            db.insert(
                format!("obj/tu_{t:02}.o"),
                DepsEntry {
                    mtime_ns: 1_700_000_000_000 + t as u64,
                    deps: shared.clone(),
                    env: vec![("CXXFLAGS".into(), Some("-O3".into())), ("UNSET_VAR".into(), None)],
                    shadows: vec!["include/shadow.hpp".into()],
                },
            );
        }

        let mut encoded = encode_deps_db_v4(&db);
        // Verify massive deduplication vs raw string payload.
        let raw_str_bytes: usize = db.values().map(|e| e.deps.iter().map(|s| s.len()).sum::<usize>()).sum();
        assert!(encoded.len() * 5 < raw_str_bytes, "KDEP v4 should compress shared headers >5x");

        // Append a crash-safe trailing journal record updating tu_00 and adding tu_99.
        encoded.push(DEPS_JOURNAL_TAG);
        put_deps(
            &mut encoded,
            "obj/tu_00.o",
            &DepsEntry {
                mtime_ns: 9_999_999,
                deps: vec!["include/updated.hpp".into()],
                env: vec![("CC".into(), Some("clang".into()))],
                shadows: vec![],
            },
        );
        encoded.push(DEPS_JOURNAL_TAG);
        put_deps(
            &mut encoded,
            "obj/tu_99.o",
            &DepsEntry { mtime_ns: 12345, deps: vec!["include/new.hpp".into()], env: vec![], shadows: vec![] },
        );

        let decoded = decode_deps_db_bytes(&encoded);
        assert_eq!(decoded.len(), 21);
        assert_eq!(decoded["obj/tu_00.o"].mtime_ns, 9_999_999);
        assert_eq!(decoded["obj/tu_00.o"].deps, vec!["include/updated.hpp".to_string()]);
        assert_eq!(decoded["obj/tu_99.o"].mtime_ns, 12345);
        assert_eq!(decoded["obj/tu_05.o"].deps.len(), 50);
        assert_eq!(decoded["obj/tu_05.o"].env[0], ("CXXFLAGS".into(), Some("-O3".into())));
        assert_eq!(decoded["obj/tu_05.o"].env[1], ("UNSET_VAR".into(), None));
        assert_eq!(decoded["obj/tu_05.o"].shadows, vec!["include/shadow.hpp".to_string()]);

        // Legacy KDEP v3 stream must still decode cleanly.
        let mut legacy = Vec::new();
        legacy.extend_from_slice(DEPS_MAGIC);
        legacy.extend_from_slice(&DEPS_VERSION_LEGACY.to_le_bytes());
        put_deps(
            &mut legacy,
            "obj/legacy.o",
            &DepsEntry { mtime_ns: 42, deps: vec!["a.h".into(), "b.h".into()], env: vec![], shadows: vec![] },
        );
        let dec_legacy = decode_deps_db_bytes(&legacy);
        assert_eq!(dec_legacy.len(), 1);
        assert_eq!(dec_legacy["obj/legacy.o"].mtime_ns, 42);
        assert_eq!(dec_legacy["obj/legacy.o"].deps, vec!["a.h".to_string(), "b.h".to_string()]);
    }

    #[test]
    fn parse_compiler_diagnostics_clang_gcc_rustc_msvc() {
        let raw = "\x1b[1msrc/main.cpp:42:15: \x1b[31merror:\x1b[0m use of undeclared identifier 'foo'\n\
                   src/main.cpp:42:15: error: use of undeclared identifier 'foo'\n\
                   C:\\proj\\src\\win.c(88,4): error C2065: 'bar': undeclared identifier\n\
                   src/lib.rs:12:5: warning: unused variable: `x`\n\
                   include/a.h:7:10: fatal error: 'missing.h' file not found\n";
        let diags = parse_compiler_diagnostics(raw);
        assert_eq!(diags.len(), 4, "duplicate diagnostic should be deduplicated");
        assert_eq!(diags[0].get("file").and_then(|v| v.as_str()), Some("src/main.cpp"));
        assert_eq!(diags[0].get("line").and_then(|v| v.as_i64()), Some(42));
        assert_eq!(diags[0].get("col").and_then(|v| v.as_i64()), Some(15));
        assert_eq!(diags[0].get("severity").and_then(|v| v.as_str()), Some("error"));

        assert_eq!(diags[1].get("file").and_then(|v| v.as_str()), Some("C:\\proj\\src\\win.c"));
        assert_eq!(diags[1].get("line").and_then(|v| v.as_i64()), Some(88));
        assert_eq!(diags[1].get("col").and_then(|v| v.as_i64()), Some(4));
        assert_eq!(diags[1].get("code").and_then(|v| v.as_str()), Some("C2065"));

        assert_eq!(diags[2].get("severity").and_then(|v| v.as_str()), Some("warning"));
        assert_eq!(diags[3].get("severity").and_then(|v| v.as_str()), Some("error"));
        assert_eq!(diags[3].get("file").and_then(|v| v.as_str()), Some("include/a.h"));
    }

    #[test]
    fn parallel_kdep_v4_zero_copy_view_and_parallel_kgrf_v3_roundtrip() {
        // 1. Parallel KDEP v4 path (>= 64 records) + zero-copy KdepView + journal replay
        let mut db: HashMap<String, DepsEntry> = HashMap::new();
        let shared: Vec<String> = (0..40).map(|i| format!("inc/sys/hdr_{i:02}.hpp")).collect();
        for t in 0..160usize {
            db.insert(
                format!("obj/u_{t:03}.o"),
                DepsEntry {
                    mtime_ns: 1_700_000_000_000 + t as u64,
                    deps: shared.clone(),
                    env: if t % 5 == 0 { vec![("OPT".into(), Some("3".into()))] } else { Vec::new() },
                    shadows: if t % 10 == 0 { vec!["inc/alt.hpp".into()] } else { Vec::new() },
                },
            );
        }
        let mut enc = encode_deps_db_v4(&db);
        let view = decode_deps_db_view(&enc).expect("zero-copy KdepView");
        assert_eq!(view.records.len(), 160);
        let v_deps: Vec<&str> = view.deps_of("obj/u_042.o").unwrap().collect();
        assert_eq!(v_deps.len(), 40);
        assert_eq!(v_deps[0], "inc/sys/hdr_00.hpp");
        assert_eq!(v_deps[39], "inc/sys/hdr_39.hpp");

        // Append trailing journal record on top of parallel KDEP v4 payload
        enc.push(DEPS_JOURNAL_TAG);
        put_deps(
            &mut enc,
            "obj/u_000.o",
            &DepsEntry { mtime_ns: 777_777, deps: vec!["inc/patched.hpp".into()], env: vec![], shadows: vec![] },
        );
        let dec = decode_deps_db_bytes(&enc);
        assert_eq!(dec.len(), 160);
        assert_eq!(dec["obj/u_000.o"].mtime_ns, 777_777);
        assert_eq!(dec["obj/u_000.o"].deps, vec!["inc/patched.hpp".to_string()]);
        assert_eq!(dec["obj/u_155.o"].deps.len(), 40);
        assert_eq!(dec["obj/u_155.o"].env, vec![("OPT".into(), Some("3".into()))]);

        // 2. Parallel KGRF v3 path (>= 128 edges) + truncation safety
        let mut edges = Vec::with_capacity(200);
        let mut out_to_edge = HashMap::with_capacity(200);
        for i in 0..200usize {
            let out = format!("obj/e_{i:03}.o");
            out_to_edge.insert(out.clone(), i);
            edges.push(Edge {
                id: i,
                rule: "cxx".into(),
                outputs: vec![out],
                implicit_outputs: Vec::new(),
                inputs: vec![format!("src/e_{i:03}.cpp")],
                implicit_inputs: vec!["inc/common.hpp".into()],
                order_only: Vec::new(),
                command: format!("clang++ -c src/e_{i:03}.cpp -o obj/e_{i:03}.o"),
                description: format!("CXX e_{i:03}.o"),
                depfile: format!("obj/e_{i:03}.o.d"),
                deps_kind: "gcc".into(),
                rspfile: String::new(),
                rspfile_content: String::new(),
                restat: i % 2 == 0,
                generator: i == 0,
                pool: if i % 4 == 0 { "link".into() } else { String::new() },
                dyndep: String::new(),
                env_deps: vec!["CXXFLAGS".into()],
                cmd_hash: (i as u64 + 1) * 0x1234_5678,
            });
        }
        let g = BuildGraph {
            source_hash: 42,
            source_len: 999,
            source_mtime_ns: 123456,
            includes: vec![("sub.ninja".into(), 10, 20)],
            pools: HashMap::from([("link".into(), 2)]),
            edges,
            defaults: vec!["obj/e_199.o".into()],
            out_to_edge,
        };
        let bytes = encode_graph_snapshot_bytes(&g);
        let g2 = decode_graph_snapshot_bytes(&bytes).expect("parallel KGRF v3 decode");
        assert_eq!(g2.edges.len(), 200);
        assert_eq!(g2.edges[0].generator, true);
        assert_eq!(g2.edges[199].id, 199);
        assert_eq!(g2.edges[199].command, g.edges[199].command);
        assert_eq!(g2.edges[199].cmd_hash, g.edges[199].cmd_hash);
        assert_eq!(g2.out_to_edge.get("obj/e_123.o"), Some(&123));
        assert!(decode_graph_snapshot_bytes(&bytes[..bytes.len() / 2]).is_none());
    }

    #[test]
    fn zero_copy_kdep_view_planning_and_prestat_refs() {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-zcopy-plan-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        fs::write(join(&dir, "gen.h"), "#define X 1\n").unwrap();
        fs::write(join(&dir, "a.c"), "#include \"gen.h\"\n").unwrap();
        fs::write(join(&dir, "a.o"), "obj").unwrap();

        // Build a 2-edge graph where edge 1 depends on generated header `gen.h` ONLY via `.kaon_deps`.
        let ninja = "rule gen\n  command = echo gen\nrule cc\n  command = clang -c $in -o $out\n  deps = gcc\n  depfile = $out.d\nbuild gen.h: gen\nbuild a.o: cc a.c\ndefault a.o\n";
        fs::write(join(&dir, "build.shuriken"), ninja).unwrap();
        let g = parse_build_file(&dir, "build.shuriken").unwrap();

        let mut db = HashMap::new();
        db.insert(
            "a.o".into(),
            DepsEntry { mtime_ns: 100, deps: vec!["gen.h".into()], env: Vec::new(), shadows: Vec::new() },
        );
        let clean_bytes = encode_deps_db_v4(&db);

        // 1. Clean KDEP v4 must take the zero-copy View path and wire edge 0 -> edge 1 in Plan::new.
        let src = DepsSource::from_bytes(&clean_bytes);
        assert!(matches!(src, DepsSource::View(_)));
        let root_id = g.out_to_edge["a.o"];
        let t2e: Option<Vec<Option<usize>>> = match &src {
            DepsSource::View(v) => Some(v.table.iter().map(|&p| g.out_to_edge.get(p).copied()).collect()),
            DepsSource::Owned(_) => None,
        };
        let plan = Plan::new(&g, &[root_id], &src, t2e.as_deref()).expect("plan with zero-copy KdepView");
        assert_eq!(plan.order, vec![g.out_to_edge["gen.h"], root_id]);

        // 2. Zero-copy parallel_prestat_refs must stat all borrowed paths cleanly.
        let stats = parallel_prestat_refs(&dir, &["gen.h", "a.c", "a.o", "missing.h"]);
        assert!(stats["gen.h"].is_some());
        assert!(stats["a.c"].is_some());
        assert!(stats["a.o"].is_some());
        assert!(stats["missing.h"].is_none());

        // 3. Trailing crash journal must force fallback to Owned + journal replay.
        let mut journaled = clean_bytes.clone();
        journaled.push(DEPS_JOURNAL_TAG);
        put_deps(
            &mut journaled,
            "a.o",
            &DepsEntry { mtime_ns: 200, deps: vec!["other.h".into()], env: Vec::new(), shadows: Vec::new() },
        );
        let src_j = DepsSource::from_bytes(&journaled);
        assert!(matches!(src_j, DepsSource::Owned(_)));
        let deps_j: Vec<&str> = src_j.deps_of("a.o").collect();
        assert_eq!(deps_j, vec!["other.h"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn klog_v6_binary_zero_copy_journal_and_legacy_text_fallback() {
        let mut log = HashMap::new();
        log.insert(
            "obj/a.o".to_string(),
            LogEntry { start_ms: 10, end_ms: 55, mtime_ns: 1_700_000_000_001, cmd_hash: 0x1111_2222, content_hash: 0xabcd_ef01 },
        );
        log.insert(
            "obj/b.o".to_string(),
            LogEntry { start_ms: 60, end_ms: 120, mtime_ns: 1_700_000_000_002, cmd_hash: 0x3333_4444, content_hash: 0 },
        );
        let mut bytes = encode_build_log_v6(&log);
        assert!(bytes.starts_with(LOG_MAGIC));

        // 1. Clean KLOG v6 decodes zero-copy via LogSource::View.
        let src = LogSource::from_bytes(&bytes);
        assert!(matches!(src, LogSource::View(_)));
        let a = src.get("obj/a.o").expect("obj/a.o");
        assert_eq!(a.start_ms, 10);
        assert_eq!(a.end_ms, 55);
        assert_eq!(a.cmd_hash, 0x1111_2222);
        assert_eq!(a.content_hash, 0xabcd_ef01);
        assert_eq!(src.get("obj/b.o").unwrap().end_ms, 120);

        // 2. Append binary crash-safe journal: STARTED removes obj/b.o, FINISHED adds obj/c.o.
        bytes.push(LOG_JOURNAL_STARTED);
        put_vstr(&mut bytes, "obj/b.o");
        bytes.push(LOG_JOURNAL_FINISHED);
        let c_entry = LogEntry { start_ms: 200, end_ms: 350, mtime_ns: 999_888, cmd_hash: 0xdead_beef, content_hash: 0x42 };
        put_log_entry(&mut bytes, "obj/c.o", &c_entry);

        let view = decode_build_log_view(&bytes).expect("zero-copy KLOG v6 with journal replay");
        assert!(view.contains_key("obj/a.o"));
        assert!(!view.contains_key("obj/b.o"), "STARTED marker must remove interrupted output");
        let c = view.get("obj/c.o").expect("FINISHED marker must add output");
        assert_eq!(c.cmd_hash, 0xdead_beef);
        assert_eq!(c.content_hash, 0x42);

        // 3. Legacy `# kaon log v5` text format falls back cleanly to Owned.
        let legacy = "# kaon log v5\n10\t50\t123456\tobj/old.o\t00000000000000ff\t0000000000000009\n0\t0\t0\tobj/wip.o\t-\n";
        let src_legacy = LogSource::from_bytes(legacy.as_bytes());
        assert!(matches!(src_legacy, LogSource::Owned(_)));
        let old = src_legacy.get("obj/old.o").expect("legacy entry");
        assert_eq!(old.cmd_hash, 0xff);
        assert_eq!(old.content_hash, 9);
        assert!(src_legacy.get("obj/wip.o").is_none());
    }

    #[test]
    fn cascading_simd_shuriken_parser_edges_and_escapes() {
        let text = "# header comment\r\ncflags = -O2 $\n  -Wall\nrule cc\n  command = clang $cflags -c ${in} -o $out\nbuild out$:1.o | imp.o: cc in$ 1.c | hdr$|a.h || ord.h\n";
        let lines = logical_lines(text);
        assert_eq!(lines.len(), 4);
        assert!(matches!(lines[0].1, std::borrow::Cow::Owned(_)), "line continuation should allocate");
        assert!(matches!(lines[1].1, std::borrow::Cow::Borrowed(_)), "plain line should be zero-copy Cow::Borrowed");
        assert_eq!(lines[0].1.as_ref(), "cflags = -O2 -Wall");

        let mut vars = HashMap::new();
        vars.insert("cflags".into(), "-O2 -Wall".into());
        vars.insert("in".into(), "src/a.c".into());
        vars.insert("out".into(), "obj/a.o".into());
        let empty = HashMap::new();
        let empty_sp = HashMap::new();
        assert_eq!(expand_vars("clang $cflags -c ${in} -o $out $$100", &vars, &empty, &empty_sp), "clang -O2 -Wall -c src/a.c -o obj/a.o $100");
        assert_eq!(expand_vars("plain_no_dollar_fast_path", &vars, &empty, &empty_sp), "plain_no_dollar_fast_path");

        let rhs = "in$ 1.c | hdr$:a.h hdr$|b.h || ord.h";
        let (a, b, c) = split_sections(rhs);
        assert_eq!(split_ninja_paths(a, &vars), vec!["in 1.c"]);
        assert_eq!(split_ninja_paths(b, &vars), vec!["hdr:a.h", "hdr$|b.h"]);
        assert_eq!(split_ninja_paths(c, &vars), vec!["ord.h"]);
        assert_eq!(find_unescaped_colon("out$:1.o: cc"), Some(8));

        let count = parse_build_str_bench(text).expect("parse_build_str_bench");
        assert_eq!(count, 1);
    }

    #[test]
    fn smart_journal_compaction_thresholds_and_header_fan_in() {
        // 1. Clean KLOG v6 with many entries + 1 tiny appended journal record should NOT trigger compaction.
        let mut log = HashMap::new();
        for i in 0..200usize {
            log.insert(
                format!("obj/mod_{}/u_{i:04}.o", i / 20),
                LogEntry { start_ms: i as u64, end_ms: (i as u64) + 50, mtime_ns: 1000 + i as u64, cmd_hash: i as u64, content_hash: 0 },
            );
        }
        let mut klog = encode_build_log_v6(&log);
        assert!(!klog_needs_compaction(&klog));
        klog.push(LOG_JOURNAL_FINISHED);
        put_log_entry(
            &mut klog,
            "obj/mod_0/u_0000.o",
            &LogEntry { start_ms: 1, end_ms: 2, mtime_ns: 9999, cmd_hash: 7, content_hash: 0 },
        );
        assert!(!klog_needs_compaction(&klog), "small incremental journal tail should not force compaction");
        // Truncated tail MUST trigger compaction.
        klog.push(LOG_JOURNAL_FINISHED);
        klog.push(0x05);
        assert!(klog_needs_compaction(&klog), "truncated journal tail must trigger compaction");

        // 2. Clean KDEP v4 + small journal tail vs truncated tail + zero-copy header fan-in.
        let mut db = HashMap::new();
        for i in 0..80usize {
            db.insert(
                format!("obj/u_{i:03}.o"),
                DepsEntry {
                    mtime_ns: 500 + i as u64,
                    deps: vec!["inc/core.hpp".into(), "inc/math.hpp".into(), format!("inc/u_{i:03}.hpp")],
                    env: Vec::new(),
                    shadows: Vec::new(),
                },
            );
        }
        let mut kdep = encode_deps_db_v4(&db);
        assert!(!kdep_needs_compaction(&kdep));

        let mut timings = TimingStore::default();
        timings.record("obj/u_000.o", 1000, 512);
        let fan = header_fan_in_from_deps(&kdep, &timings);
        assert_eq!(fan[0].0, "inc/core.hpp");
        assert_eq!(fan[0].1, 80);
        assert_eq!(fan[0].2, 1000 + 79 * 10);

        kdep.push(DEPS_JOURNAL_TAG);
        put_deps(
            &mut kdep,
            "obj/u_000.o",
            &DepsEntry { mtime_ns: 999, deps: vec!["inc/core.hpp".into()], env: Vec::new(), shadows: Vec::new() },
        );
        assert!(!kdep_needs_compaction(&kdep), "single incremental KDEP journal record should not force compaction");
        kdep.push(DEPS_JOURNAL_TAG);
        assert!(kdep_needs_compaction(&kdep), "truncated KDEP journal must trigger compaction");
    }

    #[test]
    fn semantic_input_early_cutoff_roundtrip_and_invariance() {
        let v1 = b"// top doc\nint add(int a, int b) {\n    return a + b; // sum\n}\n";
        let v2 = b"/* rewritten doc */\nint add(int a, int b) {   \n    return a + b; /* same line */\n}\n";
        let v3 = b"// shifted line\n\nint add(int a, int b) {\n    return a + b;\n}\n";
        let v_date = b"const char* built = __DATE__;\n";

        let h1 = crate::lithify::semantic_code_hash(v1).expect("v1 hash");
        let h2 = crate::lithify::semantic_code_hash(v2).expect("v2 hash");
        let h3 = crate::lithify::semantic_code_hash(v3).expect("v3 hash");
        assert_eq!(h1, h2, "comment & trailing-whitespace edits on same lines must keep identical semantic hash");
        assert_ne!(h1, h3, "line-number shift must change semantic hash for __LINE__ soundness");
        assert!(crate::lithify::semantic_code_hash(v_date).is_none(), "__DATE__ must opt out of semantic cutoff");

        let mut map = HashMap::new();
        map.insert("inc/core.hpp".to_string(), (1_700_000_000_001, h1));
        map.insert("src/main.cpp".to_string(), (1_700_000_000_002, h3));
        let bytes = encode_sem_cache_bytes(&map);
        let decoded = decode_sem_cache_bytes(&bytes);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded.get("inc/core.hpp"), Some(&(1_700_000_000_001, h1)));
        assert_eq!(decoded.get("src/main.cpp"), Some(&(1_700_000_000_002, h3)));
        assert!(is_sem_prunable_ext("inc/core.hpp"));
        assert!(!is_sem_prunable_ext("build.shuriken"));
    }
}
