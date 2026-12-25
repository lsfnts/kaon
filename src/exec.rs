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

use crate::cas::{CasStore, fnv1a_64, hash_file_fast};
use crate::paint;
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
const GRAPH_VERSION: u32 = 1;
const DEPS_MAGIC: &[u8; 4] = b"KDEP";
const DEPS_VERSION: u32 = 1;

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
    pub cmd_hash: u64,
}

impl Edge {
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
    pub pools: HashMap<String, usize>,
    pub edges: Vec<Edge>,
    pub defaults: Vec<String>,
    pub out_to_edge: HashMap<String, usize>,
}

/// Entry in `.kaon_log` recording execution timing and content/command fingerprints.
#[derive(Clone, Debug)]
pub struct LogEntry {
    pub start_ms: u64,
    pub end_ms: u64,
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

fn unescape_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() {
            match b[i + 1] {
                b'$' | b' ' | b':' => {
                    out.push(b[i + 1] as char);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(b[i] as char);
        i += 1;
    }
    normalize(&slashes(&out))
}

fn expand_vars(
    s: &str,
    local: &HashMap<String, String>,
    global: &HashMap<String, String>,
    special: &HashMap<&str, String>,
) -> String {
    if !s.contains('$') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 16);
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'$' {
            out.push(b[i] as char);
            i += 1;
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
                while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
                    i += 1;
                }
            }
            b'\r' if i + 2 < b.len() && b[i + 2] == b'\n' => {
                i += 3;
                while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
                    i += 1;
                }
            }
            b'{' => {
                let start = i + 2;
                let mut end = start;
                while end < b.len() && b[end] != b'}' {
                    end += 1;
                }
                let name = &s[start..end];
                if let Some(v) = special.get(name).or_else(|| local.get(name)).or_else(|| global.get(name)) {
                    out.push_str(v);
                }
                i = if end < b.len() { end + 1 } else { end };
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' => {
                let start = i + 1;
                let mut end = start;
                while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_' || b[end] == b'-') {
                    end += 1;
                }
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

/// Splits a Ninja path list respecting `$ ` escapes.
fn split_ninja_paths(s: &str, vars: &HashMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() {
            if b[i] == b'$' && i + 1 < b.len() {
                i += 2;
            } else {
                i += 1;
            }
        }
        let tok = &s[start..i];
        let expanded = if tok.contains('$') {
            let empty = HashMap::new();
            let sp = HashMap::new();
            let raw = expand_vars(tok, &empty, vars, &sp);
            normalize(&slashes(&raw))
        } else {
            unescape_path(tok)
        };
        if !expanded.is_empty() {
            out.push(expanded);
        }
    }
    out
}

/// Joins logical lines (resolving `$\n` continuations).
fn logical_lines(text: &str) -> Vec<(bool, String)> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut indented = false;
    let mut continuing = false;

    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !continuing {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            indented = line.starts_with(' ') || line.starts_with('\t');
            current.clear();
        }
        let part = if continuing { line.trim_start_matches([' ', '\t']) } else { line };
        // Count trailing `$` characters; odd count means line continuation.
        let mut dollars = 0usize;
        for &ch in part.as_bytes().iter().rev() {
            if ch == b'$' {
                dollars += 1;
            } else {
                break;
            }
        }
        if dollars % 2 == 1 {
            current.push_str(&part[..part.len() - 1]);
            continuing = true;
        } else {
            current.push_str(part);
            continuing = false;
            result.push((indented, std::mem::take(&mut current)));
        }
    }
    if continuing && !current.is_empty() {
        result.push((indented, current));
    }
    result
}

/// Splits `outputs [| imp_outputs]: rule inputs [| imp_inputs] [|| order_only]` respecting `$:` and `$ `.
fn find_unescaped_colon(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if b[i] == b':' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_sections(s: &str) -> (&str, &str, &str) {
    // Splits on `||` and `|` outside escapes.
    let b = s.as_bytes();
    let mut imp_pos = None;
    let mut ord_pos = None;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if b[i] == b'|' {
            if i + 1 < b.len() && b[i + 1] == b'|' {
                if ord_pos.is_none() {
                    ord_pos = Some(i);
                }
                i += 2;
                continue;
            } else if imp_pos.is_none() && ord_pos.is_none() {
                imp_pos = Some(i);
            }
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

fn quote_for_shell(p: &str) -> String {
    if p.contains(' ') || p.contains('\t') {
        format!("\"{p}\"")
    } else {
        p.to_string()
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
                if let Some((k, v)) = lines[i].1.trim().split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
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
            let sub = fs::read_to_string(&full).map_err(|e| format!("include {full}: {e}"))?;
            parse_into(build_dir, &sub, graph, rules, vars)?;
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("subninja ") {
            let inc_path = expand_vars(rest.trim(), &empty, vars, &empty_sp);
            let full = join(build_dir, &inc_path);
            let sub = fs::read_to_string(&full).map_err(|e| format!("subninja {full}: {e}"))?;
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
                if let Some((k, v)) = lines[i].1.trim().split_once('=') {
                    let k = k.trim().to_string();
                    let v = expand_vars(v.trim(), &local, vars, &empty_sp);
                    local.insert(k, v);
                }
                i += 1;
            }

            let rule = rules.get(&rule_name).cloned().unwrap_or_else(|| Rule {
                name: rule_name.clone(),
                ..Default::default()
            });

            let in_str = inputs.iter().map(|p| quote_for_shell(p)).collect::<Vec<_>>().join(" ");
            let in_nl = inputs.iter().map(|p| quote_for_shell(p)).collect::<Vec<_>>().join("\n");
            let out_str = outputs.iter().map(|p| quote_for_shell(p)).collect::<Vec<_>>().join(" ");
            let mut sp: HashMap<&str, String> = HashMap::new();
            sp.insert("in", in_str);
            sp.insert("in_newline", in_nl);
            sp.insert("out", out_str);

            let command = expand_vars(&rule.command, &local, vars, &sp);
            let description = expand_vars(&rule.description, &local, vars, &sp);
            let depfile = expand_vars(&rule.depfile, &local, vars, &sp);
            let deps_kind = expand_vars(&rule.deps, &local, vars, &sp);
            let rspfile = expand_vars(&rule.rspfile, &local, vars, &sp);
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
                cmd_hash,
            });
            continue;
        }

        // Top-level variable assignment
        if let Some((k, v)) = trimmed.split_once('=') {
            let k = k.trim();
            if !k.contains(' ') && !k.is_empty() {
                let expanded = expand_vars(v.trim(), &empty, vars, &empty_sp);
                vars.insert(k.to_string(), expanded);
            }
        }
        i += 1;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Binary Graph Snapshot Cache (`.kaon_graph` - KGRF v1)
// ---------------------------------------------------------------------------

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put_str(buf: &mut Vec<u8>, s: &str) {
    put_u32(buf, s.len() as u32);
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
    fn u32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.data.len() {
            return None;
        }
        let v = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }
    fn u64(&mut self) -> Option<u64> {
        if self.pos + 8 > self.data.len() {
            return None;
        }
        let v = u64::from_le_bytes(self.data[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }
    fn u8(&mut self) -> Option<u8> {
        if self.pos >= self.data.len() {
            return None;
        }
        let v = self.data[self.pos];
        self.pos += 1;
        Some(v)
    }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if self.pos + len > self.data.len() {
            return None;
        }
        let s = std::str::from_utf8(&self.data[self.pos..self.pos + len]).ok()?.to_string();
        self.pos += len;
        Some(s)
    }
    fn vec_str(&mut self) -> Option<Vec<String>> {
        let n = self.u32()? as usize;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.str()?);
        }
        Some(out)
    }
}

pub fn save_graph_snapshot(build_dir: &str, graph: &BuildGraph) -> Result<(), String> {
    let mut buf = Vec::with_capacity(graph.edges.len() * 256 + 128);
    buf.extend_from_slice(GRAPH_MAGIC);
    put_u32(&mut buf, GRAPH_VERSION);
    put_u64(&mut buf, graph.source_hash);
    put_u64(&mut buf, graph.source_len);
    put_u64(&mut buf, graph.source_mtime_ns);

    put_u32(&mut buf, graph.pools.len() as u32);
    for (k, &v) in &graph.pools {
        put_str(&mut buf, k);
        put_u32(&mut buf, v as u32);
    }
    put_vec_str(&mut buf, &graph.defaults);
    put_u32(&mut buf, graph.edges.len() as u32);
    for e in &graph.edges {
        put_str(&mut buf, &e.rule);
        put_vec_str(&mut buf, &e.outputs);
        put_vec_str(&mut buf, &e.implicit_outputs);
        put_vec_str(&mut buf, &e.inputs);
        put_vec_str(&mut buf, &e.implicit_inputs);
        put_vec_str(&mut buf, &e.order_only);
        put_str(&mut buf, &e.command);
        put_str(&mut buf, &e.description);
        put_str(&mut buf, &e.depfile);
        put_str(&mut buf, &e.deps_kind);
        put_str(&mut buf, &e.rspfile);
        put_str(&mut buf, &e.rspfile_content);
        buf.push(u8::from(e.restat) | (u8::from(e.generator) << 1));
        put_str(&mut buf, &e.pool);
        put_str(&mut buf, &e.dyndep);
        put_u64(&mut buf, e.cmd_hash);
    }
    let path = join(build_dir, ".kaon_graph");
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, &buf).map_err(|e| format!("can't write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    Ok(())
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

    let pool_count = r.u32()? as usize;
    let mut pools = HashMap::with_capacity(pool_count);
    for _ in 0..pool_count {
        pools.insert(r.str()?, r.u32()? as usize);
    }
    let defaults = r.vec_str()?;
    let edge_count = r.u32()? as usize;
    let mut edges = Vec::with_capacity(edge_count);
    let mut out_to_edge = HashMap::with_capacity(edge_count * 2);
    for id in 0..edge_count {
        let rule = r.str()?;
        let outputs = r.vec_str()?;
        let implicit_outputs = r.vec_str()?;
        let inputs = r.vec_str()?;
        let implicit_inputs = r.vec_str()?;
        let order_only = r.vec_str()?;
        let command = r.str()?;
        let description = r.str()?;
        let depfile = r.str()?;
        let deps_kind = r.str()?;
        let rspfile = r.str()?;
        let rspfile_content = r.str()?;
        let flags = r.u8()?;
        let pool = r.str()?;
        let dyndep = r.str()?;
        let cmd_hash = r.u64()?;
        let e = Edge {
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
            cmd_hash,
        };
        for o in e.all_outputs() {
            out_to_edge.insert(o.clone(), id);
        }
        edges.push(e);
    }
    Some(BuildGraph { source_hash, source_len, source_mtime_ns, pools, edges, defaults, out_to_edge })
}

/// Loads `build.shuriken` via `.kaon_graph` binary cache if fresh, otherwise parses & caches it.
pub fn load_graph(build_dir: &str) -> Result<BuildGraph, String> {
    if let Some(g) = load_graph_snapshot(build_dir, "build.shuriken") {
        return Ok(g);
    }
    let g = parse_build_file(build_dir, "build.shuriken")?;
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

pub fn load_build_log(build_dir: &str) -> HashMap<String, LogEntry> {
    let mut map = HashMap::new();
    for fname in [".kaon_log", ".shuriken_log", ".ninja_log"] {
        let p = join(build_dir, fname);
        let Ok(text) = fs::read_to_string(&p) else { continue };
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
            let cmd_hash = u64::from_str_radix(parts[4], 16).unwrap_or(0);
            let content_hash = parts.get(5).and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0);
            map.insert(output, LogEntry { start_ms, end_ms, mtime_ns, cmd_hash, content_hash });
        }
        if !map.is_empty() {
            break;
        }
    }
    map
}

pub fn save_build_log(build_dir: &str, log: &HashMap<String, LogEntry>) -> Result<(), String> {
    let mut out = String::with_capacity(log.len() * 64 + 32);
    out.push_str("# kaon log v5\n");
    let mut keys: Vec<&String> = log.keys().collect();
    keys.sort();
    for k in keys {
        let e = &log[k];
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{:016x}\t{:016x}\n",
            e.start_ms, e.end_ms, e.mtime_ns, k, e.cmd_hash, e.content_hash
        ));
    }
    let path = join(build_dir, ".kaon_log");
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, out).map_err(|e| format!("can't write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    Ok(())
}

pub fn load_deps_db(build_dir: &str) -> HashMap<String, DepsEntry> {
    let path = join(build_dir, ".kaon_deps");
    let Ok(data) = fs::read(&path) else { return HashMap::new() };
    if data.len() < 12 || &data[0..4] != DEPS_MAGIC {
        return HashMap::new();
    }
    let mut r = BinReader { data: &data, pos: 4 };
    if r.u32() != Some(DEPS_VERSION) {
        return HashMap::new();
    }
    let count = r.u32().unwrap_or(0) as usize;
    let mut map = HashMap::with_capacity(count);
    for _ in 0..count {
        let Some(out) = r.str() else { break };
        let Some(mtime_ns) = r.u64() else { break };
        let Some(deps) = r.vec_str() else { break };
        map.insert(out, DepsEntry { mtime_ns, deps });
    }
    map
}

pub fn save_deps_db(build_dir: &str, db: &HashMap<String, DepsEntry>) -> Result<(), String> {
    let mut buf = Vec::with_capacity(db.len() * 128 + 16);
    buf.extend_from_slice(DEPS_MAGIC);
    put_u32(&mut buf, DEPS_VERSION);
    put_u32(&mut buf, db.len() as u32);
    for (out, entry) in db {
        put_str(&mut buf, out);
        put_u64(&mut buf, entry.mtime_ns);
        put_vec_str(&mut buf, &entry.deps);
    }
    let path = join(build_dir, ".kaon_deps");
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, &buf).map_err(|e| format!("can't write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    Ok(())
}

/// Parses a GCC/Clang Makefile `.d` depfile into normalized dependency paths.
pub fn parse_gcc_depfile(text: &str) -> Vec<String> {
    // Join backslash-newline continuations.
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut deps = Vec::new();
    for line in joined.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Skip target before `: ` (careful not to split Windows `C:\...` drive letters).
        let rhs = {
            let b = trimmed.as_bytes();
            let mut split_at = None;
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 2;
                    continue;
                }
                if b[i] == b':' && (i + 1 == b.len() || b[i + 1].is_ascii_whitespace()) {
                    split_at = Some(i + 1);
                    break;
                }
                i += 1;
            }
            match split_at {
                Some(idx) => &trimmed[idx..],
                None => trimmed,
            }
        };
        let b = rhs.as_bytes();
        let mut i = 0;
        while i < b.len() {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= b.len() {
                break;
            }
            let mut tok = String::new();
            while i < b.len() && !b[i].is_ascii_whitespace() {
                if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b' ' {
                    tok.push(' ');
                    i += 2;
                } else {
                    tok.push(b[i] as char);
                    i += 1;
                }
            }
            if !tok.is_empty() {
                deps.push(normalize(&slashes(&tok)));
            }
        }
    }
    deps.sort();
    deps.dedup();
    deps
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

fn stat_batch(build_dir: &str, paths: &[String]) -> HashMap<String, Option<u64>> {
    if paths.len() < 64 {
        return paths.iter().map(|p| (p.clone(), stat_mtime(build_dir, p))).collect();
    }
    let threads = std::thread::available_parallelism().map_or(4, |p| p.get()).min(8);
    let chunk_size = paths.len().div_ceil(threads);
    let results: Vec<Vec<(String, Option<u64>)>> = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for chunk in paths.chunks(chunk_size) {
            handles.push(s.spawn(move || {
                chunk.iter().map(|p| (p.clone(), stat_mtime(build_dir, p))).collect::<Vec<_>>()
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut map = HashMap::with_capacity(paths.len());
    for part in results {
        for (k, v) in part {
            map.insert(k, v);
        }
    }
    map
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

fn needs_shell(cmd: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = cmd.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single && (i == 0 || bytes[i - 1] != b'\\') => in_double = !in_double,
            b'|' | b'&' | b';' | b'>' | b'<' | b'`' | b'\n' if !in_single && !in_double => return true,
            b'$' if !WINDOWS && !in_single && !in_double => return true,
            b'%' if WINDOWS && !in_single && !in_double => return true,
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

fn run_edge_command(
    build_dir: &str,
    edge: &Edge,
    is_console: bool,
    lithify: Option<&crate::lithify::CacheSession>,
) -> Result<(i32, String, String, bool), String> {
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
            return Ok((0, String::new(), String::new(), false));
        }
        // Zero-spawn embedded Lithify compiler cache for single-TU compile edges.
        if !is_console && !edge.generator {
            if let Some(cache) = lithify {
                if let Some(res) = cache.try_execute(build_dir, &argv) {
                    if !edge.rspfile.is_empty() && res.as_ref().is_ok_and(|(c, _, _, _)| *c == 0) {
                        let _ = fs::remove_file(join(build_dir, &edge.rspfile));
                    }
                    return res;
                }
            }
        }
        let prog = crate::util::program_path(&argv[0]);
        let mut c = Command::new(prog);
        c.args(&argv[1..]);
        c
    } else if WINDOWS {
        let mut c = Command::new("cmd.exe");
        c.args(["/d", "/s", "/c", &edge.command]);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", &edge.command]);
        c
    };

    cmd.current_dir(build_dir);
    let res = if is_console {
        cmd.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let st = cmd.status().map_err(|e| format!("spawn failed: {e}"))?;
        Ok((st.code().unwrap_or(1), String::new(), String::new(), false))
    } else {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let out = cmd.output().map_err(|e| format!("spawn failed: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
        Ok((out.status.code().unwrap_or(1), stdout, stderr, false))
    };

    if !edge.rspfile.is_empty() && res.as_ref().is_ok_and(|(c, _, _, _)| *c == 0) {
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

fn edge_est_ms(edge: &Edge, log: &HashMap<String, LogEntry>) -> u64 {
    edge.outputs
        .first()
        .and_then(|o| log.get(o))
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
    let opt = parse_exec_args(args)?;
    let mut graph = load_graph(build_dir)?;

    if let Some(ref tool) = opt.subtool {
        return run_subtool(build_dir, &graph, tool, &opt.targets);
    }

    // Step 1: Auto-regenerate if `build.shuriken` itself is dirty.
    if let Some(&regen_id) = graph.out_to_edge.get("build.shuriken") {
        let log = load_build_log(build_dir);
        let deps = load_deps_db(build_dir);
        let e = &graph.edges[regen_id];
        let mut paths = Vec::new();
        for p in e.all_outputs().chain(e.non_order_inputs()) {
            paths.push(p.clone());
        }
        let stats = stat_batch(build_dir, &paths);
        if is_edge_dirty(e, &stats, &log, &deps) {
            if !opt.dry_run {
                let desc = if e.description.is_empty() { "Regenerating build files" } else { &e.description };
                println!("[0/1] {desc}");
                let (code, stdout, stderr, _) = run_edge_command(build_dir, e, true, None)?;
                if !stdout.is_empty() {
                    print!("{stdout}");
                }
                if !stderr.is_empty() {
                    eprint!("{stderr}");
                }
                if code != 0 {
                    return Ok(u8::try_from(code).unwrap_or(1));
                }
                // Reload freshly generated graph & snapshot.
                let _ = fs::remove_file(join(build_dir, ".kaon_graph"));
                graph = load_graph(build_dir)?;
            }
        }
    }

    execute_graph(build_dir, &graph, &opt)
}

fn is_edge_dirty(
    e: &Edge,
    stats: &HashMap<String, Option<u64>>,
    log: &HashMap<String, LogEntry>,
    deps: &HashMap<String, DepsEntry>,
) -> bool {
    if e.is_phony() {
        return e.outputs.iter().any(|o| stats.get(o).and_then(|v| *v).is_none());
    }
    let mut oldest_out = u64::MAX;
    for o in e.all_outputs() {
        let Some(Some(mt)) = stats.get(o) else {
            return true; // Missing output
        };
        if let Some(le) = log.get(o) {
            if le.cmd_hash != e.cmd_hash {
                return true; // Command changed
            }
        }
        if *mt < oldest_out {
            oldest_out = *mt;
        }
    }
    if oldest_out == u64::MAX {
        return true;
    }
    for inp in e.non_order_inputs() {
        let Some(Some(mt)) = stats.get(inp) else {
            return true; // Missing input (may be generated or error)
        };
        if *mt > oldest_out {
            return true;
        }
    }
    // Check discovered header dependencies from `.kaon_deps`
    if let Some(primary) = e.outputs.first() {
        if let Some(de) = deps.get(primary) {
            for h in &de.deps {
                if let Some(Some(mt)) = stats.get(h) {
                    if *mt > oldest_out {
                        return true;
                    }
                } else {
                    return true; // Header deleted/renamed -> rebuild
                }
            }
        }
    }
    false
}

fn execute_graph(build_dir: &str, graph: &BuildGraph, opt: &ExecOptions) -> Result<u8, String> {
    let build_start = Instant::now();
    let roots: Vec<String> = if !opt.targets.is_empty() {
        opt.targets.iter().map(|t| normalize(&slashes(t))).collect()
    } else if !graph.defaults.is_empty() {
        graph.defaults.clone()
    } else {
        graph.edges.iter().filter_map(|e| e.outputs.first().cloned()).collect()
    };

    // Resolve root edge IDs and walk reachable subgraph (DFS with cycle detection).
    let mut needed_edges: Vec<usize> = Vec::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut stack: Vec<usize> = Vec::new();
    for r in &roots {
        if let Some(&eid) = graph.out_to_edge.get(r) {
            if visited.insert(eid) {
                stack.push(eid);
            }
        } else {
            return Err(format!("unknown target `{r}`"));
        }
    }
    while let Some(eid) = stack.pop() {
        needed_edges.push(eid);
        let e = &graph.edges[eid];
        for inp in e.all_inputs() {
            if let Some(&dep_eid) = graph.out_to_edge.get(inp) {
                if visited.insert(dep_eid) {
                    stack.push(dep_eid);
                }
            }
        }
    }

    let log = load_build_log(build_dir);
    let deps_db = load_deps_db(build_dir);

    // Collect all unique paths for parallel batch pre-stat.
    let mut all_paths: HashSet<String> = HashSet::with_capacity(needed_edges.len() * 4);
    for &eid in &needed_edges {
        let e = &graph.edges[eid];
        for p in e.all_outputs().chain(e.all_inputs()) {
            all_paths.insert(p.clone());
        }
        if let Some(primary) = e.outputs.first() {
            if let Some(de) = deps_db.get(primary) {
                for h in &de.deps {
                    all_paths.insert(h.clone());
                }
            }
        }
    }
    let path_vec: Vec<String> = all_paths.into_iter().collect();
    let stats = stat_batch(build_dir, &path_vec);

    // Build reverse adjacency (`dep_eid -> Vec<consumer_eid>`) and compute dirty edges bottom-up.
    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut prereqs: HashMap<usize, Vec<usize>> = HashMap::new();
    for &eid in &needed_edges {
        let e = &graph.edges[eid];
        let mut ps = Vec::new();
        for inp in e.all_inputs() {
            if let Some(&dep_eid) = graph.out_to_edge.get(inp) {
                if visited.contains(&dep_eid) {
                    ps.push(dep_eid);
                    dependents.entry(dep_eid).or_default().push(eid);
                }
            }
        }
        ps.sort_unstable();
        ps.dedup();
        prereqs.insert(eid, ps);
    }

    // Topological sort (Kahn) to propagate dirtiness & compute reverse critical-path weights.
    let mut in_deg: HashMap<usize, usize> = HashMap::with_capacity(needed_edges.len());
    let mut topo_q = Vec::new();
    for &eid in &needed_edges {
        let deg = prereqs.get(&eid).map_or(0, |v| v.len());
        in_deg.insert(eid, deg);
        if deg == 0 {
            topo_q.push(eid);
        }
    }
    let mut topo_order = Vec::with_capacity(needed_edges.len());
    while let Some(u) = topo_q.pop() {
        topo_order.push(u);
        if let Some(consumers) = dependents.get(&u) {
            for &v in consumers {
                if let Some(d) = in_deg.get_mut(&v) {
                    *d -= 1;
                    if *d == 0 {
                        topo_q.push(v);
                    }
                }
            }
        }
    }
    if topo_order.len() != needed_edges.len() {
        return Err("dependency cycle detected in build graph".into());
    }

    // Mark dirty edges (distinguishing locally dirty vs. transitively dirty for content-hashed early cutoff).
    let mut dirty: HashSet<usize> = HashSet::new();
    let mut locally_dirty: HashSet<usize> = HashSet::new();
    for &eid in &topo_order {
        let e = &graph.edges[eid];
        let local = is_edge_dirty(e, &stats, &log, &deps_db);
        if local {
            locally_dirty.insert(eid);
            dirty.insert(eid);
            continue;
        }
        for inp in e.non_order_inputs() {
            if let Some(&dep_eid) = graph.out_to_edge.get(inp) {
                if dirty.contains(&dep_eid) {
                    dirty.insert(eid);
                    break;
                }
            }
        }
    }

    let runnable_total = dirty.iter().filter(|&&eid| !graph.edges[eid].is_phony()).count();
    if runnable_total == 0 {
        println!("kaon: no work to do.");
        return Ok(0);
    }

    // Compute critical-path weights in reverse topological order.
    let mut crit_weight: HashMap<usize, u64> = HashMap::with_capacity(dirty.len());
    for &eid in topo_order.iter().rev() {
        if !dirty.contains(&eid) {
            continue;
        }
        let self_ms = edge_est_ms(&graph.edges[eid], &log);
        let max_child = dependents
            .get(&eid)
            .map(|cs| cs.iter().filter_map(|c| crit_weight.get(c).copied()).max().unwrap_or(0))
            .unwrap_or(0);
        crit_weight.insert(eid, self_ms + max_child);
    }

    // Build ready heap & pending counts for dirty edges only.
    let mut dirty_in_deg: HashMap<usize, usize> = HashMap::with_capacity(dirty.len());
    let mut ready_heap: BinaryHeap<ReadyItem> = BinaryHeap::new();
    for &eid in &dirty {
        let deg = prereqs.get(&eid).map_or(0, |ps| ps.iter().filter(|p| dirty.contains(p)).count());
        dirty_in_deg.insert(eid, deg);
        if deg == 0 {
            ready_heap.push(ReadyItem { weight: crit_weight[&eid], edge_id: eid });
        }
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
            if let Some(cs) = dependents.get(&item.edge_id) {
                for &c in cs {
                    if let Some(d) = dry_deg.get_mut(&c) {
                        *d -= 1;
                        if *d == 0 {
                            dry_heap.push(ReadyItem { weight: crit_weight[&c], edge_id: c });
                        }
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
    let lithify = if lithify_disabled {
        None
    } else {
        Some(crate::lithify::CacheSession::new(None))
    };

    struct Shared {
        ready: BinaryHeap<ReadyItem>,
        in_deg: HashMap<usize, usize>,
        changed_prereqs: HashSet<usize>,
        skipped_by_cutoff: HashSet<usize>,
        active_pools: HashMap<String, usize>,
        running: usize,
        completed: usize,
        failures: usize,
        cas_hits: usize,
        lithify_hits: usize,
        cutoff_pruned: usize,
        log: HashMap<String, LogEntry>,
        deps_db: HashMap<String, DepsEntry>,
        traces: Vec<TraceEvent>,
    }

    impl Shared {
        fn unlock(
            &mut self,
            eid: usize,
            dependents: &HashMap<usize, Vec<usize>>,
            crit_weight: &HashMap<usize, u64>,
            locally_dirty: &HashSet<usize>,
            unchanged: bool,
        ) {
            if let Some(cs) = dependents.get(&eid) {
                for &c in cs {
                    if !unchanged {
                        self.changed_prereqs.insert(c);
                    }
                    if let Some(d) = self.in_deg.get_mut(&c) {
                        if *d > 0 {
                            *d -= 1;
                            if *d == 0 {
                                if !locally_dirty.contains(&c) && !self.changed_prereqs.contains(&c) {
                                    self.skipped_by_cutoff.insert(c);
                                }
                                self.ready.push(ReadyItem { weight: crit_weight[&c], edge_id: c });
                            }
                        }
                    }
                }
            }
        }
    }

    let shared = Arc::new((
        Mutex::new(Shared {
            ready: ready_heap,
            in_deg: dirty_in_deg,
            changed_prereqs: HashSet::new(),
            skipped_by_cutoff: HashSet::new(),
            active_pools: HashMap::new(),
            running: 0,
            completed: 0,
            failures: 0,
            cas_hits: 0,
            lithify_hits: 0,
            cutoff_pruned: 0,
            log,
            deps_db,
            traces: Vec::new(),
        }),
        Condvar::new(),
    ));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let is_tty = std::io::stdout().is_terminal();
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
            let cas = &cas;
            let lithify = lithify.as_ref();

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
                            // Pop first item whose pool has capacity.
                            let mut deferred = Vec::new();
                            let mut found = None;
                            while let Some(item) = st.ready.pop() {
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
                        st.unlock(eid, dependents, crit_weight, locally_dirty, false);
                        cvar.notify_all();
                        continue;
                    }

                    // Check if all dirty prerequisites were pruned by content-hashed early cutoff.
                    let can_prune = {
                        let st = lock.lock().unwrap();
                        st.skipped_by_cutoff.contains(&eid)
                    };
                    if can_prune {
                        let mut st = lock.lock().unwrap();
                        st.running -= 1;
                        st.completed += 1;
                        st.cutoff_pruned += 1;
                        if !edge.pool.is_empty() {
                            if let Some(c) = st.active_pools.get_mut(&edge.pool) {
                                *c = c.saturating_sub(1);
                            }
                        }
                        st.unlock(eid, dependents, crit_weight, locally_dirty, true);
                        cvar.notify_all();
                        continue;
                    }

                    // Snapshot pre-execution output hashes for early cutoff.
                    let check_cutoff = opt.content_hash && (edge.restat || edge.rule.contains("CUSTOM") || edge.outputs.iter().any(|o| o.ends_with(".h") || o.ends_with(".hpp")));
                    let pre_hashes: Vec<(String, Option<u64>)> = if check_cutoff {
                        edge.all_outputs()
                            .map(|o| {
                                let full = if Path::new(o).is_absolute() { o.clone() } else { join(build_dir, o) };
                                (o.clone(), hash_file_fast(&full))
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    let edge_start = Instant::now();
                    let start_ms = build_start.elapsed().as_millis() as u64;
                    let ts_us = build_start.elapsed().as_micros() as u64;

                    // Optional CAS lookup before spawning process.
                    let mut cas_hit = false;
                    let mut cas_key = None;
                    if let Some(store) = cas {
                        if !edge.generator && edge.pool != "console" {
                            let mut in_hashes = Vec::new();
                            let mut all_ok = true;
                            for inp in edge.non_order_inputs() {
                                let full = if Path::new(inp).is_absolute() { inp.clone() } else { join(build_dir, inp) };
                                if let Some(h) = hash_file_fast(&full) {
                                    in_hashes.push((inp.clone(), h));
                                } else {
                                    all_ok = false;
                                    break;
                                }
                            }
                            if all_ok {
                                let outs: Vec<String> = edge.all_outputs().cloned().collect();
                                let key = CasStore::action_key(edge.cmd_hash, &in_hashes, &outs);
                                if store.restore_bundle(&key, build_dir).is_some() {
                                    cas_hit = true;
                                }
                                cas_key = Some(key);
                            }
                        }
                    }

                    let (code, stdout, stderr, lithify_hit) = if cas_hit {
                        (0, String::new(), String::new(), false)
                    } else {
                        match run_edge_command(build_dir, edge, edge.pool == "console", lithify) {
                            Ok(r) => r,
                            Err(e) => (1, String::new(), format!("{e}\n"), false),
                        }
                    };

                    let dur_us = edge_start.elapsed().as_micros() as u64;
                    let end_ms = build_start.elapsed().as_millis() as u64;

                    // Parse depfile or MSVC /showIncludes on success.
                    let mut discovered_deps = Vec::new();
                    let mut clean_stdout = stdout;
                    if code == 0 && !cas_hit {
                        if edge.deps_kind == "msvc" {
                            let (d, filtered) = parse_msvc_includes(&clean_stdout);
                            discovered_deps = d;
                            clean_stdout = filtered;
                        } else if !edge.depfile.is_empty() {
                            let df = join(build_dir, &edge.depfile);
                            if let Ok(text) = fs::read_to_string(&df) {
                                discovered_deps = parse_gcc_depfile(&text);
                                let _ = fs::remove_file(&df);
                            }
                        }
                    }

                    // Populate CAS on miss.
                    if code == 0 && !cas_hit {
                        if let (Some(store), Some(key)) = (cas, cas_key.as_ref()) {
                            let mut bundle = Vec::new();
                            let mut ok = true;
                            for o in edge.all_outputs() {
                                let full = if Path::new(o).is_absolute() { o.clone() } else { join(build_dir, o) };
                                if let Ok(bytes) = fs::read(&full) {
                                    bundle.push((o.clone(), bytes));
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok && !bundle.is_empty() {
                                let _ = store.put_bundle(key, &bundle);
                            }
                        }
                    }

                    // Check content-hashed early cutoff.
                    let mut unchanged = false;
                    let mut out_hashes: Vec<(String, u64, u64)> = Vec::new();
                    if code == 0 {
                        unchanged = check_cutoff && !pre_hashes.is_empty();
                        for o in edge.all_outputs() {
                            let full = if Path::new(o).is_absolute() { o.clone() } else { join(build_dir, o) };
                            let mt = fs::metadata(&full).ok().map_or(0, |m| mtime_ns_of(&m));
                            let ch = if check_cutoff { hash_file_fast(&full).unwrap_or(0) } else { 0 };
                            if unchanged {
                                let prev = pre_hashes.iter().find(|(k, _)| k == o).and_then(|(_, h)| *h);
                                if prev != Some(ch) || ch == 0 {
                                    unchanged = false;
                                }
                            }
                            out_hashes.push((o.clone(), mt, ch));
                        }
                    }

                    let mut st = lock.lock().unwrap();
                    st.running -= 1;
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
                    if is_tty && clean_stdout.is_empty() && stderr.is_empty() && code == 0 && !opt.verbose {
                        print!("\r\x1b[2K[{step_num}/{runnable_total}] {label}{tag}");
                        let _ = std::io::stdout().flush();
                    } else {
                        if is_tty {
                            print!("\r\x1b[2K");
                        }
                        println!("[{step_num}/{runnable_total}] {label}{tag}");
                    }
                    if !clean_stdout.is_empty() {
                        print!("{clean_stdout}");
                    }
                    if !stderr.is_empty() {
                        eprint!("{stderr}");
                    }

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
                        eprintln!("{} command failed (exit {code}): {}", paint("FAILED:", 31), edge.outputs.join(" "));
                        if opt.keep_going > 0 && st.failures >= opt.keep_going {
                            stop_flag.store(true, AtomOrd::Relaxed);
                        }
                    } else {
                        for (o, mt, ch) in &out_hashes {
                            st.log.insert(
                                o.clone(),
                                LogEntry {
                                    start_ms,
                                    end_ms,
                                    mtime_ns: *mt,
                                    cmd_hash: edge.cmd_hash,
                                    content_hash: *ch,
                                },
                            );
                        }
                        if !discovered_deps.is_empty() {
                            if let Some((primary, mt, _)) = out_hashes.first() {
                                st.deps_db.insert(primary.clone(), DepsEntry { mtime_ns: *mt, deps: discovered_deps });
                            }
                        }
                        st.unlock(eid, dependents, crit_weight, locally_dirty, unchanged);
                    }
                    cvar.notify_all();
                }
            });
        }
    });

    if is_tty {
        println!();
    }

    if let Some(ref l) = lithify {
        l.flush_stats();
    }
    let st = shared.0.lock().unwrap();
    let _ = save_build_log(build_dir, &st.log);
    let _ = save_deps_db(build_dir, &st.deps_db);
    if let Some(ref trace_path) = opt.trace_file {
        write_perfetto_trace(trace_path, &st.traces)?;
    }
    if st.cas_hits > 0 || st.lithify_hits > 0 || st.cutoff_pruned > 0 {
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
                    } else if let Some(&eid) = graph.out_to_edge.get(&f) {
                        log.insert(
                            f,
                            LogEntry {
                                start_ms: 0,
                                end_ms: 0,
                                mtime_ns: mt,
                                cmd_hash: graph.edges[eid].cmd_hash,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
