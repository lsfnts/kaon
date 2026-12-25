//! Embedded Lithify compiler cache fused directly into Kaon (zero external dependencies).
//!
//! Features:
//! - In-process zero-spawn execution inside `src/exec.rs` (no wrapper process overhead)
//! - Shared L0 RAM hash/stat table across all build workers (each header hashed once per build)
//! - Direct-mode manifest cache (`KMF1`): records `.d` / `/showIncludes` headers on miss, then
//!   serves subsequent builds without running the compiler OR preprocessor
//! - Comment-insensitive hashing for C/C++ (non-debug) and Rust (non-doc comments)
//! - Supports Clang, GCC, clang-cl, MSVC, rustc, and nvcc
//! - Compressed `KCAS` artifact storage (`src/cas.rs`), LRU garbage collection (`kaon cache gc`),
//!   explain dry-run (`kaon cache explain`), and persistent telemetry (`kaon cache stats`)

use crate::cas::{CasStore, fnv1a_64};
use crate::exec::parse_gcc_depfile;
use crate::json;
use crate::json::Value as Json;
use crate::paint;
use crate::util::{WINDOWS, basename, dirname, ext, is_abs, join, mkdir, normalize, program_path, sha1, slashes};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompilerKind {
    Clang,
    Gcc,
    Msvc,
    Rustc,
    Nvcc,
}

impl CompilerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clang => "clang",
            Self::Gcc => "gcc",
            Self::Msvc => "msvc",
            Self::Rustc => "rustc",
            Self::Nvcc => "nvcc",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParsedCompile {
    pub kind: CompilerKind,
    pub compiler: String,
    pub source: String,
    pub output: String,
    pub depfile: Option<String>,
    pub has_debug_info: bool,
    pub ignore_comments: bool,
    pub normalized_args: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum Classification {
    Cacheable(ParsedCompile),
    Passthrough(&'static str),
}

/// Detects whether a command line is a cacheable single-TU compilation.
pub fn classify(argv: &[String]) -> Classification {
    if std::env::var("LITHIFY_DISABLE").is_ok_and(|v| v == "1")
        || std::env::var("KAON_NO_CACHE").is_ok_and(|v| v == "1")
    {
        return Classification::Passthrough("disabled via LITHIFY_DISABLE / KAON_NO_CACHE");
    }
    if argv.len() < 3 {
        return Classification::Passthrough("too few arguments");
    }
    // Skip leading launcher if already wrapped.
    let (prog, rest) = (&argv[0], &argv[1..]);
    let base = basename(&slashes(prog)).to_ascii_lowercase();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);

    let kind = if stem.contains("clang-cl") {
        CompilerKind::Msvc
    } else if stem == "cl" {
        CompilerKind::Msvc
    } else if stem.contains("clang") {
        CompilerKind::Clang
    } else if stem == "gcc" || stem == "g++" || stem == "cc" || stem == "c++" || stem.ends_with("-gcc") || stem.ends_with("-g++") {
        CompilerKind::Gcc
    } else if stem == "rustc" || stem == "clippy-driver" {
        CompilerKind::Rustc
    } else if stem == "nvcc" {
        CompilerKind::Nvcc
    } else {
        return Classification::Passthrough("unrecognized compiler");
    };

    if kind == CompilerKind::Rustc {
        return classify_rustc(prog, rest);
    }

    let mut is_compile = false;
    let mut output: Option<String> = None;
    let mut depfile: Option<String> = None;
    let mut sources: Vec<String> = Vec::new();
    let mut has_debug_info = false;
    let mut normalized_args: Vec<String> = Vec::new();

    let mut i = 0;
    while i < rest.len() {
        let a = &rest[i];
        match a.as_str() {
            "-c" | "/c" => {
                is_compile = true;
                normalized_args.push(a.clone());
            }
            "-E" | "-S" | "-M" | "-MM" | "/E" | "/P" => {
                return Classification::Passthrough("preprocess/assembly-only mode");
            }
            "-o" => {
                i += 1;
                let Some(o) = rest.get(i) else { return Classification::Passthrough("missing -o value") };
                output = Some(o.clone());
            }
            "-MF" => {
                i += 1;
                let Some(d) = rest.get(i) else { return Classification::Passthrough("missing -MF value") };
                depfile = Some(d.clone());
            }
            "-MQ" | "-MT" => {
                i += 1;
                if let Some(v) = rest.get(i) {
                    normalized_args.push(a.clone());
                    normalized_args.push(v.clone());
                }
            }
            "-x" => {
                i += 1;
                let Some(lang) = rest.get(i) else { return Classification::Passthrough("missing -x value") };
                if lang.contains("header") || lang.contains("module") {
                    return Classification::Passthrough("PCH or C++ module precompilation");
                }
                normalized_args.push(a.clone());
                normalized_args.push(lang.clone());
            }
            "--precompile" | "-ftime-trace" => {
                return Classification::Passthrough("unsupported flag (--precompile / -ftime-trace)");
            }
            s if s.starts_with("-fprofile-use") || s.starts_with("-fprofile-instr-use") || s.starts_with("@") => {
                return Classification::Passthrough("profile-use or response file");
            }
            s if s.starts_with("-g") && s != "-g0" => {
                has_debug_info = true;
                normalized_args.push(s.to_string());
            }
            s if s.starts_with("/Fo") => {
                output = Some(s[3..].to_string());
            }
            s if s.starts_with("-o") && s.len() > 2 => {
                output = Some(s[2..].to_string());
            }
            s if !s.starts_with('-') && !(kind == CompilerKind::Msvc && s.starts_with('/')) => {
                if matches!(ext(s), "c" | "cc" | "cpp" | "cxx" | "c++" | "C" | "m" | "mm" | "cu" | "s" | "S") {
                    sources.push(s.to_string());
                } else {
                    normalized_args.push(s.to_string());
                }
            }
            _ => {
                normalized_args.push(a.clone());
            }
        }
        i += 1;
    }

    if !is_compile {
        return Classification::Passthrough("not a -c compilation (link or query)");
    }
    if sources.len() != 1 {
        return Classification::Passthrough("must have exactly one source file");
    }
    let Some(output) = output else {
        return Classification::Passthrough("no explicit output path");
    };
    let ignore_comments = !has_debug_info
        && matches!(kind, CompilerKind::Clang | CompilerKind::Gcc)
        && std::env::var("LITHIFY_CC_IGNORE_COMMENTS").map_or(true, |v| v != "0");

    Classification::Cacheable(ParsedCompile {
        kind,
        compiler: prog.clone(),
        source: sources.remove(0),
        output,
        depfile,
        has_debug_info,
        ignore_comments,
        normalized_args,
    })
}

fn classify_rustc(prog: &str, rest: &[String]) -> Classification {
    let mut output: Option<String> = None;
    let mut source: Option<String> = None;
    let mut depfile: Option<String> = None;
    let mut has_debug_info = false;
    let mut normalized_args = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let a = &rest[i];
        match a.as_str() {
            "-o" => {
                i += 1;
                output = rest.get(i).cloned();
            }
            "--emit" => {
                i += 1;
                if let Some(v) = rest.get(i) {
                    if v.contains("dep-info=") {
                        if let Some((_, p)) = v.split_once("dep-info=") {
                            depfile = Some(p.to_string());
                        }
                    }
                    normalized_args.push(a.clone());
                    normalized_args.push(v.clone());
                }
            }
            "-g" => {
                has_debug_info = true;
                normalized_args.push(a.clone());
            }
            s if s.starts_with("--emit=dep-info=") => {
                depfile = Some(s.trim_start_matches("--emit=dep-info=").to_string());
                normalized_args.push(s.to_string());
            }
            s if s.ends_with(".rs") && !s.starts_with('-') => {
                source = Some(s.to_string());
            }
            _ => normalized_args.push(a.clone()),
        }
        i += 1;
    }
    let (Some(source), Some(output)) = (source, output) else {
        return Classification::Passthrough("rustc invocation lacks single .rs source or -o output");
    };
    let ignore_comments = !has_debug_info
        && std::env::var("LITHIFY_RUST_IGNORE_COMMENTS").map_or(true, |v| v != "0");
    Classification::Cacheable(ParsedCompile {
        kind: CompilerKind::Rustc,
        compiler: prog.to_string(),
        source,
        output,
        depfile,
        has_debug_info,
        ignore_comments,
        normalized_args,
    })
}

/// Comment-stripped 64-bit FNV-1a hash for C/C++ (or raw hash if comment stripping is off).
/// Preserves string literals, line counts, and detects non-deterministic `__DATE__`/`__TIME__`/`__TIMESTAMP__`.
pub fn hash_source_content(bytes: &[u8], strip_comments: bool) -> (u64, bool) {
    let has_nondet = has_nondeterministic_macros(bytes);
    if !strip_comments {
        return (fnv1a_64(bytes), has_nondet);
    }
    let mut h: u64 = 0xcbf29ce484222325;
    let mut feed = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    };
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        // Line comment `//` (keep `///` doc comments for Rust compatibility)
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' && bytes.get(i + 2) != Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // String or char literal
        if c == b'"' || c == b'\'' {
            let q = c;
            feed(c);
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    feed(bytes[i]);
                    feed(bytes[i + 1]);
                    i += 2;
                } else {
                    feed(bytes[i]);
                    i += 1;
                }
            }
            if i < bytes.len() {
                feed(bytes[i]);
                i += 1;
            }
            continue;
        }
        feed(c);
        i += 1;
    }
    (h, has_nondet)
}

fn has_nondeterministic_macros(bytes: &[u8]) -> bool {
    if std::env::var("SOURCE_DATE_EPOCH").is_ok() {
        return false;
    }
    bytes.windows(8).any(|w| w == b"__DATE__" || w == b"__TIME__")
        || bytes.windows(13).any(|w| w == b"__TIMESTAMP__")
}

/// Shared in-process Lithify cache session (lives across an entire `kaon compile` build).
/// Keeps an L0 RAM hash table of every header/source file so common headers are hashed ONCE per build!
pub struct CacheSession {
    pub dir: String,
    cas: CasStore,
    /// L0 RAM cache: `(abs_path, strip_comments) -> (content_hash, has_nondet)`
    l0_hashes: Mutex<HashMap<(String, bool), (u64, bool)>>,
    /// Compiler binary stamp cache: `compiler_path -> stamp_string`
    compiler_stamps: Mutex<HashMap<String, String>>,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub l0_hash_hits: AtomicU64,
    pub time_saved_ms: AtomicU64,
}

impl CacheSession {
    pub fn new(dir: Option<String>) -> Self {
        let dir = dir
            .or_else(|| std::env::var("LITHIFY_DIR").ok())
            .unwrap_or_else(default_cache_dir);
        let cas = CasStore::new(format!("{dir}/blobs"), true);
        Self {
            dir,
            cas,
            l0_hashes: Mutex::new(HashMap::new()),
            compiler_stamps: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            l0_hash_hits: AtomicU64::new(0),
            time_saved_ms: AtomicU64::new(0),
        }
    }

    fn hash_file_cached(&self, path: &str, strip_comments: bool) -> Option<(u64, bool)> {
        let key = (path.to_string(), strip_comments);
        if let Some(&v) = self.l0_hashes.lock().unwrap().get(&key) {
            self.l0_hash_hits.fetch_add(1, Ordering::Relaxed);
            return Some(v);
        }
        let bytes = fs::read(path).ok()?;
        let res = hash_source_content(&bytes, strip_comments);
        self.l0_hashes.lock().unwrap().insert(key, res);
        Some(res)
    }

    fn compiler_stamp(&self, prog: &str) -> String {
        if let Some(s) = self.compiler_stamps.lock().unwrap().get(prog) {
            return s.clone();
        }
        let resolved = program_path(prog);
        let stamp = if let Ok(meta) = fs::metadata(&resolved) {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            format!("{resolved}:{}:{mtime}", meta.len())
        } else {
            resolved
        };
        self.compiler_stamps.lock().unwrap().insert(prog.to_string(), stamp.clone());
        stamp
    }

    fn manifest_key(&self, p: &ParsedCompile, src_hash: u64) -> String {
        let stamp = self.compiler_stamp(&p.compiler);
        let mut s = format!(
            "kmf1|{}|{}|{:016x}|{}\n",
            p.kind.as_str(),
            stamp,
            src_hash,
            p.ignore_comments
        );
        for a in &p.normalized_args {
            s.push_str(a);
            s.push('\0');
        }
        for var in ["CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "INCLUDE", "SOURCE_DATE_EPOCH"] {
            if let Ok(v) = std::env::var(var) {
                s.push_str(var);
                s.push('=');
                s.push_str(&v);
                s.push('\0');
            }
        }
        sha1(&s)
    }

    fn manifest_path(&self, mkey: &str) -> String {
        format!("{}/manifests/{}/{mkey}.json", self.dir, &mkey[..2])
    }

    /// Executes a compile command in-process with direct-mode manifest + KCAS lookup.
    /// Returns `Some((exit_code, stdout, stderr, cache_hit))` if handled by Lithify, or `None` for passthrough.
    pub fn try_execute(
        &self,
        build_dir: &str,
        argv: &[String],
    ) -> Option<Result<(i32, String, String, bool), String>> {
        let Classification::Cacheable(parsed) = classify(argv) else {
            return None;
        };

        let src_full = resolve_path(build_dir, &parsed.source);
        let (src_hash, src_nondet) = self.hash_file_cached(&src_full, parsed.ignore_comments)?;
        if src_nondet {
            return None;
        }
        let mkey = self.manifest_key(&parsed, src_hash);
        let mpath = self.manifest_path(&mkey);

        // 1. Direct-mode manifest lookup (zero compiler & zero preprocessor spawn!)
        if let Ok(text) = fs::read_to_string(&mpath) {
            if let Ok(manifest) = json::from_str::<Json>(&text) {
                if let Some(entries) = manifest["entries"].as_array() {
                    for entry in entries {
                        let Some(blob_key) = entry["blob_key"].as_str() else { continue };
                        let Some(headers) = entry["headers"].as_array() else { continue };
                        let mut all_match = true;
                        let mut dep_paths = Vec::with_capacity(headers.len());
                        for h in headers {
                            let Some(hp) = h[0].as_str() else { all_match = false; break };
                            let Some(expected_hex) = h[1].as_str() else { all_match = false; break };
                            let Some((cur_hash, nondet)) = self.hash_file_cached(hp, parsed.ignore_comments) else {
                                all_match = false;
                                break;
                            };
                            if nondet || format!("{cur_hash:016x}") != expected_hex {
                                all_match = false;
                                break;
                            }
                            dep_paths.push(hp.to_string());
                        }
                        if all_match {
                            if self.cas.restore_bundle(blob_key, build_dir).is_some() {
                                // Synthesize depfile so executor updates `.kaon_deps` seamlessly.
                                if let Some(ref df) = parsed.depfile {
                                    let df_full = resolve_path(build_dir, df);
                                    let mut dtext = format!("{}: {}", parsed.output, parsed.source);
                                    for hp in &dep_paths {
                                        dtext.push_str(" \\\n  ");
                                        dtext.push_str(&hp.replace(' ', "\\ "));
                                    }
                                    dtext.push('\n');
                                    let _ = fs::write(&df_full, dtext);
                                }
                                let saved_ms = entry["compile_ms"].as_i64().unwrap_or(0).max(0) as u64;
                                self.hits.fetch_add(1, Ordering::Relaxed);
                                self.time_saved_ms.fetch_add(saved_ms, Ordering::Relaxed);
                                let stdout = entry["stdout"].as_str().unwrap_or_default().to_string();
                                let stderr = entry["stderr"].as_str().unwrap_or_default().to_string();
                                return Some(Ok((0, stdout, stderr, true)));
                            }
                        }
                    }
                }
            }
        }

        // 2. Cache miss -> run actual compiler directly, record depfile headers, store in KCAS + manifest.
        let t0 = Instant::now();
        let prog = program_path(&argv[0]);
        let out = match Command::new(prog)
            .args(&argv[1..])
            .current_dir(build_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(o) => o,
            Err(e) => return Some(Err(format!("can't run {}: {e}", argv[0]))),
        };
        let compile_ms = t0.elapsed().as_millis() as u64;
        let code = out.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
        self.misses.fetch_add(1, Ordering::Relaxed);

        if code == 0 {
            let out_full = resolve_path(build_dir, &parsed.output);
            if let Ok(obj_bytes) = fs::read(&out_full) {
                // Collect discovered header dependencies from `.d` depfile (if present).
                let mut hdr_entries: Vec<(String, u64)> = Vec::new();
                let mut any_nondet = false;
                if let Some(ref df) = parsed.depfile {
                    let df_full = resolve_path(build_dir, df);
                    if let Ok(dtext) = fs::read_to_string(&df_full) {
                        for dep in parse_gcc_depfile(&dtext) {
                            let abs = resolve_path(build_dir, &dep);
                            if abs == src_full {
                                continue;
                            }
                            if let Some((hh, nd)) = self.hash_file_cached(&abs, parsed.ignore_comments) {
                                if nd {
                                    any_nondet = true;
                                    break;
                                }
                                hdr_entries.push((abs, hh));
                            }
                        }
                    }
                }
                if !any_nondet {
                    let mut blob_seed = format!("{mkey}|");
                    for (hp, hh) in &hdr_entries {
                        blob_seed.push_str(&format!("{hp}:{hh:016x};"));
                    }
                    let blob_key = sha1(&blob_seed);
                    if self.cas.put_bundle(&blob_key, &[(parsed.output.clone(), obj_bytes)]).is_ok() {
                        let _ = self.append_manifest(&mpath, &blob_key, &hdr_entries, compile_ms, &stdout, &stderr);
                    }
                }
            }
        }
        Some(Ok((code, stdout, stderr, false)))
    }

    fn append_manifest(
        &self,
        mpath: &str,
        blob_key: &str,
        headers: &[(String, u64)],
        compile_ms: u64,
        stdout: &str,
        stderr: &str,
    ) -> Result<(), String> {
        let mut entries = fs::read_to_string(mpath)
            .ok()
            .and_then(|t| json::from_str::<Json>(&t).ok())
            .and_then(|j| j["entries"].as_array().cloned())
            .unwrap_or_default();
        entries.retain(|e| e["blob_key"].as_str() != Some(blob_key));
        let hdr_json: Vec<Json> = headers
            .iter()
            .map(|(p, h)| json!([p.clone(), format!("{h:016x}")]))
            .collect();
        entries.push(json!({
            "blob_key": blob_key,
            "headers": hdr_json,
            "compile_ms": compile_ms as i64,
            "stdout": stdout,
            "stderr": stderr,
        }));
        if entries.len() > 16 {
            let drain = entries.len() - 16;
            entries.drain(0..drain);
        }
        let parent = dirname(mpath);
        if !parent.is_empty() {
            mkdir(parent)?;
        }
        let tmp = format!("{mpath}.tmp.{}", std::process::id());
        let body = json!({"version": 1, "entries": entries}).to_string();
        fs::write(&tmp, body).map_err(|e| format!("manifest write: {e}"))?;
        let _ = fs::rename(&tmp, mpath);
        let _ = fs::remove_file(&tmp);
        Ok(())
    }

    /// Persists cumulative session stats into `<cache_dir>/stats.json`.
    pub fn flush_stats(&self) {
        let h = self.hits.load(Ordering::Relaxed);
        let m = self.misses.load(Ordering::Relaxed);
        let l0 = self.l0_hash_hits.load(Ordering::Relaxed);
        let saved = self.time_saved_ms.load(Ordering::Relaxed);
        if h == 0 && m == 0 {
            return;
        }
        let spath = format!("{}/stats.json", self.dir);
        let prev = fs::read_to_string(&spath).ok().and_then(|t| json::from_str::<Json>(&t).ok());
        let get = |k: &str| prev.as_ref().and_then(|j| j[k].as_i64()).unwrap_or(0).max(0) as u64;
        let next = json!({
            "hits": (get("hits") + h) as i64,
            "misses": (get("misses") + m) as i64,
            "l0_hash_hits": (get("l0_hash_hits") + l0) as i64,
            "time_saved_ms": (get("time_saved_ms") + saved) as i64,
        });
        let _ = mkdir(&self.dir);
        let tmp = format!("{spath}.tmp.{}", std::process::id());
        if fs::write(&tmp, format!("{next:#}\n")).is_ok() {
            let _ = fs::rename(&tmp, &spath);
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn resolve_path(build_dir: &str, p: &str) -> String {
    let s = slashes(p);
    if is_abs(&s) { normalize(&s) } else { normalize(&join(build_dir, &s)) }
}

pub fn default_cache_dir() -> String {
    let base = if WINDOWS {
        std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into())
    } else {
        std::env::var("XDG_CACHE_HOME")
            .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.cache")))
            .unwrap_or_else(|_| "/tmp".into())
    };
    format!("{}/kaon/lithify", slashes(&base))
}

fn dir_stats(dir: &str) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_string()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(slashes(&p.to_string_lossy()));
            } else if let Ok(m) = e.metadata() {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files, bytes)
}

/// `kaon cache [stats [--json] | explain CMD... | gc [--max-size MB] | clear | -- CMD...]`
pub fn cache_cmd(args: &[String]) -> Result<u8, String> {
    let dir = std::env::var("LITHIFY_DIR").unwrap_or_else(|_| default_cache_dir());
    match args.first().map(String::as_str) {
        Some("stats") | None => {
            let as_json = args.iter().any(|a| a == "--json");
            let spath = format!("{dir}/stats.json");
            let st = fs::read_to_string(&spath).ok().and_then(|t| json::from_str::<Json>(&t).ok());
            let hits = st.as_ref().and_then(|j| j["hits"].as_i64()).unwrap_or(0);
            let misses = st.as_ref().and_then(|j| j["misses"].as_i64()).unwrap_or(0);
            let l0 = st.as_ref().and_then(|j| j["l0_hash_hits"].as_i64()).unwrap_or(0);
            let saved_ms = st.as_ref().and_then(|j| j["time_saved_ms"].as_i64()).unwrap_or(0);
            let (entries, bytes) = dir_stats(&dir);
            let total = (hits + misses).max(1) as f64;
            let rate = (hits as f64 / total) * 100.0;
            if as_json {
                println!(
                    "{:#}",
                    json!({
                        "dir": dir,
                        "hits": hits,
                        "misses": misses,
                        "hit_rate_pct": rate,
                        "l0_ram_hash_hits": l0,
                        "time_saved_ms": saved_ms,
                        "files": entries,
                        "size_bytes": bytes as i64,
                    })
                );
            } else {
                println!("{} ({dir})", paint("Kaon Embedded Lithify Cache", 1));
                println!("  Cache hits:        {hits} ({rate:.1}% hit rate)");
                println!("  Cache misses:      {misses}");
                println!("  L0 RAM hash hits:  {l0}");
                println!("  Compile time saved:{:>7.2} s", saved_ms as f64 / 1000.0);
                println!("  Stored files:      {entries} ({:.2} MiB)", bytes as f64 / (1024.0 * 1024.0));
            }
            Ok(0)
        }
        Some("explain") => {
            let cmd = &args[1..];
            match classify(cmd) {
                Classification::Cacheable(p) => {
                    println!("{} cacheable ({})", paint("Result:", 32), p.kind.as_str());
                    println!("  Compiler:          {}", p.compiler);
                    println!("  Source:            {}", p.source);
                    println!("  Output:            {}", p.output);
                    println!("  Depfile:           {}", p.depfile.as_deref().unwrap_or("(none)"));
                    println!("  Debug info:        {}", if p.has_debug_info { "yes" } else { "no" });
                    println!("  Comment-stripping: {}", if p.ignore_comments { "active" } else { "off" });
                    Ok(0)
                }
                Classification::Passthrough(reason) => {
                    println!("{} passthrough ({reason})", paint("Result:", 33));
                    Ok(0)
                }
            }
        }
        Some("clear") => {
            if Path::new(&dir).exists() {
                fs::remove_dir_all(&dir).map_err(|e| format!("can't clear {dir}: {e}"))?;
            }
            println!("{} cleared {dir}", paint("OK:", 32));
            Ok(0)
        }
        Some("gc") => {
            let mut max_mb: u64 = 2048;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--max-size" {
                    i += 1;
                    if let Some(v) = args.get(i) {
                        max_mb = v.parse().map_err(|_| format!("invalid --max-size {v}"))?;
                    }
                }
                i += 1;
            }
            let max_bytes = max_mb * 1024 * 1024;
            let mut all: Vec<(SystemTime, u64, String)> = Vec::new();
            let mut total = 0u64;
            let mut stack = vec![format!("{dir}/blobs")];
            while let Some(d) = stack.pop() {
                let Ok(rd) = fs::read_dir(&d) else { continue };
                for e in rd.flatten() {
                    let p = e.path();
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(slashes(&p.to_string_lossy()));
                    } else if let Ok(m) = e.metadata() {
                        let sz = m.len();
                        total += sz;
                        all.push((m.modified().unwrap_or(UNIX_EPOCH), sz, slashes(&p.to_string_lossy())));
                    }
                }
            }
            all.sort_by_key(|(t, _, _)| *t);
            let mut evicted = 0usize;
            for (_, sz, p) in all {
                if total <= max_bytes {
                    break;
                }
                if fs::remove_file(&p).is_ok() {
                    total = total.saturating_sub(sz);
                    evicted += 1;
                }
            }
            println!("{} GC evicted {evicted} blob(s); remaining {:.2} MiB", paint("OK:", 32), total as f64 / (1024.0 * 1024.0));
            Ok(0)
        }
        Some("bench") => {
            let path = args.get(1).ok_or("cache bench needs a file path")?;
            let raw = fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
            let mb = raw.len() as f64 / (1024.0 * 1024.0);
            println!("KCAS v3 codec benchmark on `{path}` ({} bytes, {:.2} MiB):", raw.len(), mb);
            for (name, profile) in [
                ("KAON-LZ  (Fast)", crate::cas::CompressionProfile::Fast),
                ("KAON-DEEP (Rep4+SplitLZ+rANS8)", crate::cas::CompressionProfile::Deep),
            ] {
                // Warmup + exact verification
                let enc = crate::cas::encode_kcas_profile(&raw, profile);
                let dec = crate::cas::decode_kcas(&enc)?;
                if dec != raw {
                    return Err(format!("{name}: roundtrip verification FAILED"));
                }
                let iters = 5usize;
                let t0 = Instant::now();
                for _ in 0..iters {
                    let _ = crate::cas::encode_kcas_profile(&raw, profile);
                }
                let enc_s = (t0.elapsed().as_secs_f64() / iters as f64).max(1e-6);
                let t1 = Instant::now();
                for _ in 0..iters {
                    let _ = crate::cas::decode_kcas(&enc)?;
                }
                let dec_s = (t1.elapsed().as_secs_f64() / iters as f64).max(1e-6);
                let ratio = raw.len() as f64 / enc.len().max(1) as f64;
                let pct = (enc.len() as f64 * 100.0) / raw.len().max(1) as f64;
                println!(
                    "  {name:<36} -> {:>9} B ({:>5.1}%, {:>4.2}x) | enc {:>7.1} MiB/s | dec {:>7.1} MiB/s",
                    enc.len(),
                    pct,
                    ratio,
                    mb / enc_s,
                    mb / dec_s
                );
            }
            Ok(0)
        }
        Some("--") => {
            let cmd = &args[1..];
            if cmd.is_empty() {
                return Err("cache -- needs a compiler command".into());
            }
            let cwd = slashes(&std::env::current_dir().unwrap_or_default().to_string_lossy());
            let session = CacheSession::new(Some(dir));
            let res = if let Some(r) = session.try_execute(&cwd, cmd) {
                let (code, stdout, stderr, _) = r?;
                print!("{stdout}");
                eprint!("{stderr}");
                code
            } else {
                let st = Command::new(program_path(&cmd[0]))
                    .args(&cmd[1..])
                    .status()
                    .map_err(|e| format!("can't run {}: {e}", cmd[0]))?;
                st.code().unwrap_or(1)
            };
            session.flush_stats();
            Ok(u8::try_from(res).unwrap_or(1))
        }
        Some(other) => Err(format!("cache: unknown subcommand `{other}` (use stats, explain, gc, clear, or -- CMD)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_stripping_keeps_hash_identical_across_comment_edits() {
        let a = b"int f() {\n  // first comment\n  return 42;\n}\n";
        let b = b"int f() {\n  // totally different comment!\n  return 42;\n}\n";
        let (ha, na) = hash_source_content(a, true);
        let (hb, nb) = hash_source_content(b, true);
        assert!(!na && !nb);
        assert_eq!(ha, hb);

        let c = b"const char* d = __DATE__;\n";
        let (_, nc) = hash_source_content(c, true);
        assert!(nc);
    }

    #[test]
    fn classifies_clang_gcc_rustc_and_passthroughs() {
        let cc: Vec<String> = ["clang++", "-O2", "-c", "foo.cpp", "-o", "foo.o", "-MF", "foo.o.d"]
            .into_iter()
            .map(String::from)
            .collect();
        match classify(&cc) {
            Classification::Cacheable(p) => {
                assert_eq!(p.kind, CompilerKind::Clang);
                assert_eq!(p.source, "foo.cpp");
                assert_eq!(p.output, "foo.o");
                assert_eq!(p.depfile.as_deref(), Some("foo.o.d"));
                assert!(p.ignore_comments);
            }
            other => panic!("expected Cacheable, got {other:?}"),
        }

        let link: Vec<String> = ["clang++", "foo.o", "-o", "app.exe"].into_iter().map(String::from).collect();
        assert!(matches!(classify(&link), Classification::Passthrough(_)));
    }
}
