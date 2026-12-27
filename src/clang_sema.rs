//! Zero-dependency Clang/LLVM-MinGW Sema, Macro, Clang-Tidy, and P1689 Module Engine
//! backed by Kaon's KCAS v3 (`KAON-DEEP`) content-addressed disk cache.
//!
//! Auto-discovers `clang++`, `clang`, `clang-tidy`, and `clang-scan-deps` (including
//! `D:\Program Files\llvm-mingw\bin`, `C:\Program Files\llvm-mingw\bin`, `LLVM_MINGW_DIR`,
//! `KAON_LLVM_DIR`, `xclang`, and `PATH`) without linking LLVM/libclang or adding any crate deps.

use crate::cas::{CompressionProfile, decode_kcas, encode_kcas_profile, khash64};
use crate::cpp_index::CppWorkspaceIndex;
use crate::json;
use crate::json::Value as Json;
use crate::live::{CheckCmd, Stop};
use crate::util::{dirname, is_file, join, mkdir, normalize, slashes, which};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

// ---------------------------------------------------------------------------
// Toolchain Auto-Discovery (llvm-mingw / LLVM / xclang / PATH)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct ClangToolchain {
    pub clang_pp: Option<String>,
    pub clang: Option<String>,
    pub clang_tidy: Option<String>,
    pub clang_scan_deps: Option<String>,
    pub version: String,
    pub target: String,
    pub is_llvm_mingw: bool,
}

static DISCOVERED_TOOLCHAIN: OnceLock<ClangToolchain> = OnceLock::new();

impl ClangToolchain {
    /// Returns the cached auto-discovered Clang/LLVM-MinGW toolchain.
    pub fn discover() -> &'static ClangToolchain {
        DISCOVERED_TOOLCHAIN.get_or_init(Self::discover_uncached)
    }

    pub fn discover_uncached() -> ClangToolchain {
        let mut search_dirs: Vec<String> = Vec::new();
        for env_key in ["KAON_LLVM_DIR", "XCLANG_ROOT", "LLVM_MINGW_DIR", "LLVM_DIR"] {
            if let Ok(v) = std::env::var(env_key) {
                let p = normalize(&slashes(&v));
                if !p.is_empty() {
                    let bin = join(&p, "bin");
                    if Path::new(&bin).is_dir() {
                        search_dirs.push(bin);
                    }
                    search_dirs.push(p);
                }
            }
        }
        if cfg!(windows) {
            for cand in [
                "D:/Program Files/llvm-mingw/bin",
                "C:/Program Files/llvm-mingw/bin",
                "D:/llvm-mingw/bin",
                "C:/llvm-mingw/bin",
                "C:/Program Files/LLVM/bin",
                "D:/Program Files/LLVM/bin",
            ] {
                if Path::new(cand).is_dir() {
                    search_dirs.push(cand.to_string());
                }
            }
            if let Ok(home) = std::env::var("USERPROFILE") {
                let xclang = normalize(&slashes(&format!("{home}/.local/xclang/bin")));
                if Path::new(&xclang).is_dir() {
                    search_dirs.push(xclang);
                }
            }
        } else {
            if let Ok(home) = std::env::var("HOME") {
                let xclang = normalize(&slashes(&format!("{home}/.local/xclang/bin")));
                if Path::new(&xclang).is_dir() {
                    search_dirs.push(xclang);
                }
            }
            for cand in ["/usr/local/bin", "/usr/bin", "/opt/homebrew/opt/llvm/bin"] {
                if Path::new(cand).is_dir() {
                    search_dirs.push(cand.to_string());
                }
            }
        }

        let find_tool = |name: &str| -> Option<String> {
            let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
            // Prefer xclang, as builds do, then PATH, then auto-discovered llvm-mingw / LLVM dirs.
            if let Some(p) = crate::xclang::tool(name).or_else(|| which(name)) {
                return Some(normalize(&slashes(&p)));
            }
            for d in &search_dirs {
                let full = join(d, &exe);
                if is_file(&full) {
                    return Some(normalize(&slashes(&full)));
                }
            }
            None
        };

        let mut tc = ClangToolchain {
            clang_pp: find_tool("clang++"),
            clang: find_tool("clang"),
            clang_tidy: find_tool("clang-tidy"),
            clang_scan_deps: find_tool("clang-scan-deps"),
            version: String::new(),
            target: String::new(),
            is_llvm_mingw: false,
        };

        // If `clang++` came from PATH (e.g. an older or minimal clang) without clang-tidy/scan-deps,
        // still pick up clang-tidy and clang-scan-deps from llvm-mingw seamlessly (already handled by `find_tool`).
        if let Some(ref cpp) = tc.clang_pp {
            let lower = cpp.to_ascii_lowercase();
            tc.is_llvm_mingw = lower.contains("llvm-mingw");
            if let Ok(out) = Command::new(cpp).arg("--version").output() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines() {
                    let t = line.trim();
                    if tc.version.is_empty() && t.contains("clang version") {
                        tc.version = t.to_string();
                    } else if let Some(tgt) = t.strip_prefix("Target:") {
                        tc.target = tgt.trim().to_string();
                        if tc.target.contains("mingw") || tc.target.contains("windows-gnu") {
                            tc.is_llvm_mingw = true;
                        }
                    }
                }
            }
        }
        tc
    }
}

// ---------------------------------------------------------------------------
// KCAS v3 Content-Addressed Sema Disk Cache (`.kaon/sema-cas/`)
// ---------------------------------------------------------------------------

fn sema_cache_path(ws_root: &str, namespace: &str, key_hash: u64) -> Option<String> {
    if ws_root.is_empty() {
        return None;
    }
    let dir = join(&join(&join(ws_root, ".kaon"), "sema-cas"), namespace);
    let _ = mkdir(&dir);
    Some(join(&dir, &format!("{key_hash:016x}.kcas")))
}

fn sema_cache_get(ws_root: &str, namespace: &str, key_hash: u64) -> Option<String> {
    let path = sema_cache_path(ws_root, namespace, key_hash)?;
    let raw = fs::read(&path).ok()?;
    let decoded = decode_kcas(&raw).ok()?;
    String::from_utf8(decoded).ok()
}

fn sema_cache_put(ws_root: &str, namespace: &str, key_hash: u64, payload: &str) {
    if let Some(path) = sema_cache_path(ws_root, namespace, key_hash) {
        let enc = encode_kcas_profile(payload.as_bytes(), CompressionProfile::Deep);
        let _ = fs::write(&path, enc);
    }
}

/// Builds the common compiler arguments for a C/C++ file (respecting compile_commands.json,
/// header compilation context, and `-std=c++23` default). Modules aren't there, except for those that the project built.
fn build_clang_args(ws: &CppWorkspaceIndex, file_path: &str) -> (String, Vec<String>, String, &'static str) {
    let tc = ClangToolchain::discover();
    let lower = file_path.to_ascii_lowercase();
    let is_c = lower.ends_with(".c");
    let is_header = lower.ends_with(".h")
        || lower.ends_with(".hpp")
        || lower.ends_with(".hh")
        || lower.ends_with(".hxx");
    let cc = ws.compile_cmd_for(file_path);

    let compiler = if let Some(entry) = cc {
        // Clang with the options of MSVC doesn't take these here.
        let name = entry.compiler.to_ascii_lowercase();
        if name.contains("clang") && !name.contains("clang-cl") {
            entry.compiler.clone()
        } else if is_c {
            tc.clang.clone().unwrap_or_else(|| entry.compiler.clone())
        } else {
            tc.clang_pp.clone().unwrap_or_else(|| entry.compiler.clone())
        }
    } else if is_c {
        tc.clang.clone().unwrap_or_else(|| "clang".into())
    } else {
        tc.clang_pp.clone().unwrap_or_else(|| "clang++".into())
    };

    let lang_flag = if is_c {
        "c"
    } else if is_header {
        if lower.ends_with(".h") && compiler.to_ascii_lowercase().ends_with("clang") {
            "c-header"
        } else {
            "c++-header"
        }
    } else {
        "c++"
    };

    let mut args = Vec::new();
    let file_dir = dirname(file_path);
    if !file_dir.is_empty() {
        args.push(format!("-I{file_dir}"));
    }

    let mut cwd = String::new();
    if let Some(entry) = cc {
        // Clang doesn't know those of GCC for modules, or means something else.
        let is_clang = entry.compiler.to_ascii_lowercase().contains("clang");
        for a in entry.args.iter().filter(|a| is_clang || !a.starts_with("-fmodule") && !a.starts_with("-fdeps-")) {
            if !a.ends_with(".c")
                && !a.ends_with(".cpp")
                && !a.ends_with(".cc")
                && !a.ends_with(".cxx")
                && !a.ends_with(".cppm")
                && !a.ends_with(".ixx")
            {
                args.push(a.clone());
            }
        }
        if !is_c && entry.std_flag.is_none() {
            args.push("-std=c++23".into());
        }
        if !entry.directory.is_empty() && Path::new(&entry.directory).is_dir() {
            cwd = entry.directory.clone();
        }
    } else if !is_c {
        args.push("-std=c++23".into());
    }

    (compiler, args, cwd, lang_flag)
}

/// How to check a file with Clang, if there is one. The modules that it imports come from `ide_cli::module_plan`.
pub fn clang_cmd(ws: &CppWorkspaceIndex, file_path: &str) -> Option<CheckCmd> {
    ClangToolchain::discover().clang_pp.as_ref()?;
    let (compiler, args, cwd, lang) = build_clang_args(ws, file_path);
    Some(CheckCmd { compiler, args, cwd, lang, ..Default::default() })
}

fn cache_key_for(
    ws: &CppWorkspaceIndex,
    tc: &ClangToolchain,
    file_path: &str,
    text: &str,
    args: &[String],
    extra: &str,
) -> u64 {
    let mut buf = Vec::with_capacity(text.len() + 256);
    // The answer also depends on the headers and modules that the file uses.
    buf.extend_from_slice(&ws.dependency_stamp(file_path).to_le_bytes());
    buf.extend_from_slice(tc.version.as_bytes());
    buf.push(0);
    buf.extend_from_slice(extra.as_bytes());
    buf.push(0);
    buf.extend_from_slice(file_path.as_bytes());
    buf.push(0);
    for a in args {
        buf.extend_from_slice(a.as_bytes());
        buf.push(0);
    }
    buf.extend_from_slice(text.as_bytes());
    khash64(&buf)
}

// ---------------------------------------------------------------------------
// 1. Sema JSON AST Enrichment (`clang++ -Xclang -ast-dump=json -fsyntax-only`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct SemaSymbol {
    pub name: String,
    pub kind: String,
    pub line: usize,       // 0-indexed
    pub col: usize,        // 0-indexed
    pub end_col: usize,    // 0-indexed exclusive
    pub qual_type: String,
    pub desugared_type: Option<String>,
    pub constexpr_val: Option<String>,
    pub is_auto: bool,
    pub is_template_spec: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SemaInfo {
    pub symbols: Vec<SemaSymbol>,
    pub from_cache: bool,
}

impl SemaInfo {
    /// Looks up a Sema-resolved symbol by line & column (or by name fallback on the same line).
    pub fn find_at(&self, line: usize, col: usize, word: &str) -> Option<&SemaSymbol> {
        // Exact line + column hit first
        if let Some(s) = self.symbols.iter().find(|s| {
            s.line == line && col >= s.col.saturating_sub(1) && col <= s.end_col.max(s.col + s.name.len() + 1)
        }) {
            return Some(s);
        }
        // Same line + matching identifier name
        if !word.is_empty() {
            if let Some(s) = self.symbols.iter().find(|s| s.line == line && s.name == word) {
                return Some(s);
            }
            // Any declaration of that name in this TU
            if let Some(s) = self.symbols.iter().find(|s| s.name == word) {
                return Some(s);
            }
        }
        None
    }

    /// Formats a rich Markdown hover snippet from Clang Sema type info.
    pub fn format_hover(sym: &SemaSymbol) -> String {
        let mut out = format!("```cpp\n{} // Clang Sema ({})\n```", sym.qual_type, sym.kind);
        if let Some(ref v) = sym.constexpr_val {
            if !v.is_empty() {
                out.push_str(&format!("\n\n**Evaluated:** `= {v}`"));
            }
        }
        if let Some(ref d) = sym.desugared_type {
            if d != &sym.qual_type && !d.is_empty() {
                out.push_str(&format!("\n\n**Desugared:** `{d}`"));
            }
        }
        if sym.is_template_spec {
            out.push_str("\n\n*(Template specialization)*");
        }
        out
    }

    /// Extracts the primary user-defined type name from a `qual_type` for `typeDefinition` jumps.
    pub fn extract_type_ident(qual_type: &str) -> Option<String> {
        // Strip qualifiers, pointers, refs, template args, and leading namespaces
        let cleaned = qual_type
            .replace("const ", "")
            .replace("volatile ", "")
            .replace("struct ", "")
            .replace("class ", "")
            .replace("enum ", "");
        let base = cleaned.split('<').next().unwrap_or(&cleaned);
        let base = base.trim_matches(|c: char| c == '*' || c == '&' || c.is_whitespace());
        let last = base.rsplit("::").next().unwrap_or(base).trim();
        if last.is_empty()
            || matches!(
                last,
                "int" | "long" | "short" | "char" | "bool" | "float" | "double" | "void" | "unsigned" | "signed" | "auto"
            )
        {
            return None;
        }
        Some(last.to_string())
    }
}

/// Queries Clang's C++23 Sema JSON AST for `text` (cached in KCAS v3 `.kaon/sema-cas/ast/`).
pub fn query_sema_ast(ws: &CppWorkspaceIndex, file_path: &str, text: &str) -> Option<SemaInfo> {
    let tc = ClangToolchain::discover();
    tc.clang_pp.as_ref()?;

    let mut cmd = clang_cmd(ws, file_path)?;
    let key = cache_key_for(ws, tc, file_path, text, &cmd.args, "ast-v3");

    if let Some(cached) = sema_cache_get(&ws.root, "ast", key) {
        if let Ok(val) = json::from_str::<Json>(&cached) {
            return Some(SemaInfo {
                symbols: deserialize_sema_symbols(&val),
                from_cache: true,
            });
        }
    }

    if let Some(p) = crate::ide_cli::module_plan(ws, file_path, &Default::default()) {
        cmd.add_modules(&p.build(None, &Stop::default()));
    }
    let symbols = crate::live::declarations(&cmd, text)?;

    // Persist compact symbol table to KCAS v3 cache (orders of magnitude smaller than raw Clang AST)
    let serialized = serialize_sema_symbols(&symbols).to_string();
    sema_cache_put(&ws.root, "ast", key, &serialized);

    Some(SemaInfo { symbols, from_cache: false })
}

fn serialize_sema_symbols(syms: &[SemaSymbol]) -> Json {
    let arr: Vec<Json> = syms
        .iter()
        .map(|s| {
            json!({
                "n": s.name,
                "k": s.kind,
                "l": s.line,
                "c": s.col,
                "e": s.end_col,
                "q": s.qual_type,
                "d": s.desugared_type,
                "v": s.constexpr_val,
                "a": s.is_auto,
                "t": s.is_template_spec
            })
        })
        .collect();
    Json::Array(arr)
}

fn deserialize_sema_symbols(val: &Json) -> Vec<SemaSymbol> {
    let mut out = Vec::new();
    if let Some(arr) = val.as_array() {
        for v in arr {
            out.push(SemaSymbol {
                name: v["n"].as_str().unwrap_or_default().to_string(),
                kind: v["k"].as_str().unwrap_or_default().to_string(),
                line: v["l"].as_u64().unwrap_or(0) as usize,
                col: v["c"].as_u64().unwrap_or(0) as usize,
                end_col: v["e"].as_u64().unwrap_or(0) as usize,
                qual_type: v["q"].as_str().unwrap_or_default().to_string(),
                desugared_type: v["d"].as_str().map(String::from),
                constexpr_val: v["v"].as_str().map(String::from),
                is_auto: v["a"].as_bool().unwrap_or(false),
                is_template_spec: v["t"].as_bool().unwrap_or(false),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 2. Preprocessor Macro Expansion & Inactive `#ifdef` Branch Detection
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct InactiveRange {
    pub start_line: usize, // 0-indexed inclusive
    pub end_line: usize,   // 0-indexed inclusive
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct MacroInfo {
    /// Exact active macros (`NAME` -> `#define NAME ...` body) from `clang++ -E -dM`.
    pub defines: HashMap<String, String>,
    /// Inactive `#if`/`#ifdef`/`#ifndef`/`#elifdef`/`#else` line ranges in `text`.
    pub inactive_ranges: Vec<InactiveRange>,
    pub from_cache: bool,
}

/// Queries Clang's exact macro table (`-E -dM`) and computes inactive `#ifdef` branches.
pub fn query_macros_and_branches(ws: &CppWorkspaceIndex, file_path: &str, text: &str) -> Option<MacroInfo> {
    let tc = ClangToolchain::discover();
    tc.clang_pp.as_ref()?;

    let (compiler, args, cwd, lang_flag) = build_clang_args(ws, file_path);
    let key = cache_key_for(ws, tc, file_path, text, &args, "macros-v1");

    let raw_dm = if let Some(cached) = sema_cache_get(&ws.root, "macros", key) {
        (cached, true)
    } else {
        let mut cmd = Command::new(&compiler);
        cmd.args(["-E", "-dM"]);
        for a in &args {
            cmd.arg(a);
        }
        if !cwd.is_empty() {
            cmd.current_dir(&cwd);
        }
        cmd.args(["-x", lang_flag, "-"]);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());

        let mut child = cmd.spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let out = child.wait_with_output().ok()?;
        let s = String::from_utf8_lossy(&out.stdout).into_owned();
        if !s.is_empty() {
            sema_cache_put(&ws.root, "macros", key, &s);
        }
        (s, false)
    };

    Some(MacroInfo { from_cache: raw_dm.1, ..macro_info(text, &raw_dm.0) })
}

/// `listed` are the `#define` lines that are known at the end of `text`.
pub fn macro_info(text: &str, listed: &str) -> MacroInfo {
    let mut defines = HashMap::new();
    for line in listed.lines() {
        if let Some(rest) = line.strip_prefix("#define ") {
            let name_end = rest
                .find(|c: char| c.is_whitespace() || c == '(')
                .unwrap_or(rest.len());
            let name = &rest[..name_end];
            if !name.is_empty() {
                defines.insert(name.to_string(), line.to_string());
            }
        }
    }

    let inactive_ranges = compute_inactive_branches(text, &defines);
    MacroInfo { defines, inactive_ranges, from_cache: false }
}

fn eval_pp_cond(expr: &str, defines: &HashMap<String, String>) -> Option<bool> {
    let e = expr.trim();
    if e == "0" || e == "false" {
        return Some(false);
    }
    if e == "1" || e == "true" {
        return Some(true);
    }
    if let Some(rest) = e.strip_prefix("defined") {
        let inner = rest.trim().trim_start_matches('(').trim_end_matches(')').trim();
        if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Some(defines.contains_key(inner));
        }
    }
    if let Some(rest) = e.strip_prefix("!defined") {
        let inner = rest.trim().trim_start_matches('(').trim_end_matches(')').trim();
        if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Some(!defines.contains_key(inner));
        }
    }
    // Single macro identifier `#if FOO`
    if !e.is_empty() && e.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        if let Some(def) = defines.get(e) {
            let val = def
                .strip_prefix("#define ")
                .and_then(|r| r.strip_prefix(e))
                .unwrap_or("")
                .trim();
            return Some(val != "0" && !val.is_empty());
        }
        return Some(false);
    }
    None
}

fn compute_inactive_branches(text: &str, defines: &HashMap<String, String>) -> Vec<InactiveRange> {
    struct Frame {
        parent_active: bool,
        branch_taken: bool,
        cur_active: bool,
        inactive_start: Option<usize>,
        reason: String,
    }
    let mut stack: Vec<Frame> = Vec::new();
    let mut out: Vec<InactiveRange> = Vec::new();

    for (ln, raw) in text.lines().enumerate() {
        let t = raw.trim();
        if !t.starts_with('#') {
            continue;
        }
        let d = t[1..].trim_start();
        let parent_active = stack.last().is_none_or(|f| f.cur_active);

        if let Some(rest) = d.strip_prefix("ifdef").filter(|r| r.starts_with(char::is_whitespace)) {
            let name = rest.split_whitespace().next().unwrap_or("");
            let cond = defines.contains_key(name);
            let active = parent_active && cond;
            stack.push(Frame {
                parent_active,
                branch_taken: cond,
                cur_active: active,
                inactive_start: if !active && parent_active { Some(ln + 1) } else { None },
                reason: format!("`{name}` is not defined"),
            });
        } else if let Some(rest) = d.strip_prefix("ifndef").filter(|r| r.starts_with(char::is_whitespace)) {
            let name = rest.split_whitespace().next().unwrap_or("");
            let cond = !defines.contains_key(name);
            let active = parent_active && cond;
            stack.push(Frame {
                parent_active,
                branch_taken: cond,
                cur_active: active,
                inactive_start: if !active && parent_active { Some(ln + 1) } else { None },
                reason: format!("`{name}` is defined"),
            });
        } else if let Some(rest) = d.strip_prefix("if").filter(|r| r.starts_with(char::is_whitespace) || r.starts_with('(')) {
            let cond = eval_pp_cond(rest, defines).unwrap_or(true);
            let active = parent_active && cond;
            stack.push(Frame {
                parent_active,
                branch_taken: cond,
                cur_active: active,
                inactive_start: if !active && parent_active { Some(ln + 1) } else { None },
                reason: format!("condition `{}` is false", rest.trim()),
            });
        } else if let Some(rest) = d.strip_prefix("elifdef").filter(|r| r.starts_with(char::is_whitespace)) {
            if let Some(f) = stack.last_mut() {
                if let Some(s) = f.inactive_start.take() {
                    if ln > s {
                        out.push(InactiveRange { start_line: s, end_line: ln - 1, reason: f.reason.clone() });
                    }
                }
                let name = rest.split_whitespace().next().unwrap_or("");
                let cond = !f.branch_taken && defines.contains_key(name);
                if cond {
                    f.branch_taken = true;
                }
                f.cur_active = f.parent_active && cond;
                if !f.cur_active && f.parent_active {
                    f.inactive_start = Some(ln + 1);
                    f.reason = format!("`{name}` is not defined");
                }
            }
        } else if let Some(rest) = d.strip_prefix("elifndef").filter(|r| r.starts_with(char::is_whitespace)) {
            if let Some(f) = stack.last_mut() {
                if let Some(s) = f.inactive_start.take() {
                    if ln > s {
                        out.push(InactiveRange { start_line: s, end_line: ln - 1, reason: f.reason.clone() });
                    }
                }
                let name = rest.split_whitespace().next().unwrap_or("");
                let cond = !f.branch_taken && !defines.contains_key(name);
                if cond {
                    f.branch_taken = true;
                }
                f.cur_active = f.parent_active && cond;
                if !f.cur_active && f.parent_active {
                    f.inactive_start = Some(ln + 1);
                    f.reason = format!("`{name}` is defined");
                }
            }
        } else if let Some(rest) = d.strip_prefix("elif").filter(|r| r.starts_with(char::is_whitespace) || r.starts_with('(')) {
            if let Some(f) = stack.last_mut() {
                if let Some(s) = f.inactive_start.take() {
                    if ln > s {
                        out.push(InactiveRange { start_line: s, end_line: ln - 1, reason: f.reason.clone() });
                    }
                }
                let cond = !f.branch_taken && eval_pp_cond(rest, defines).unwrap_or(true);
                if cond {
                    f.branch_taken = true;
                }
                f.cur_active = f.parent_active && cond;
                if !f.cur_active && f.parent_active {
                    f.inactive_start = Some(ln + 1);
                    f.reason = format!("condition `{}` is false", rest.trim());
                }
            }
        } else if d.strip_prefix("else").is_some_and(|r| {
            let rt = r.trim_start();
            (r.is_empty() || r.starts_with(char::is_whitespace) || r.starts_with("//") || r.starts_with("/*"))
                && (rt.is_empty() || rt.starts_with("//") || rt.starts_with("/*"))
        }) {
            if let Some(f) = stack.last_mut() {
                if let Some(s) = f.inactive_start.take() {
                    if ln > s {
                        out.push(InactiveRange { start_line: s, end_line: ln - 1, reason: f.reason.clone() });
                    }
                }
                let cond = !f.branch_taken;
                f.branch_taken = true;
                f.cur_active = f.parent_active && cond;
                if !f.cur_active && f.parent_active {
                    f.inactive_start = Some(ln + 1);
                    f.reason = "earlier `#if` branch was taken".into();
                }
            }
        } else if d.starts_with("endif") {
            if let Some(f) = stack.pop() {
                if let Some(s) = f.inactive_start {
                    if ln > s {
                        out.push(InactiveRange { start_line: s, end_line: ln - 1, reason: f.reason });
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 3. Clang-Tidy & Static Analyzer with YAML Fix-Its (`clang-tidy --export-fixes`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct TidyFix {
    pub file: String,
    pub offset: usize,
    pub length: usize,
    pub replacement: String,
    pub check_name: String,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct TidyDiagnostic {
    pub line: usize,       // 0-indexed
    pub col: usize,        // 0-indexed
    pub severity: u8,      // 1 = error, 2 = warning, 3 = note
    pub check_name: String,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct TidyReport {
    pub diagnostics: Vec<TidyDiagnostic>,
    pub fixes: Vec<TidyFix>,
    pub from_cache: bool,
}

/// Runs `clang-tidy` on `file_path` with optional `checks` (e.g. `"modernize-*,bugprone-*"`),
/// capturing diagnostics AND automated YAML fix-its, cached in KCAS v3.
pub fn run_clang_tidy(
    ws: &CppWorkspaceIndex,
    file_path: &str,
    checks: Option<&str>,
) -> Option<TidyReport> {
    tidy_job(ws, file_path, checks)?.run(&AtomicBool::new(false))
}

/// All that a run of clang-tidy needs, so that it doesn't keep the index.
pub struct TidyJob {
    root: String,
    file: String,
    exe: String,
    checks: String,
    args: Vec<String>,
    cwd: String,
    key: u64,
}

pub fn tidy_job(ws: &CppWorkspaceIndex, file_path: &str, checks: Option<&str>) -> Option<TidyJob> {
    let tc = ClangToolchain::discover();
    let tidy_exe = tc.clang_tidy.as_ref()?;
    let text = fs::read_to_string(file_path).ok()?;
    let (_, args, cwd, _) = build_clang_args(ws, file_path);

    let checks_str = checks.unwrap_or("bugprone-*,modernize-use-nullptr,modernize-use-override,performance-*");
    let key = cache_key_for(ws, tc, file_path, &text, &args, &format!("tidy-v1:{checks_str}"));

    Some(TidyJob {
        root: ws.root.clone(),
        file: file_path.into(),
        exe: tidy_exe.clone(),
        checks: checks_str.into(),
        args,
        cwd,
        key,
    })
}

impl TidyJob {
    /// `None` if it can't run, or if `cancel` was set before the end.
    pub fn run(&self, cancel: &AtomicBool) -> Option<TidyReport> {
        if let Some(cached) = sema_cache_get(&self.root, "tidy", self.key) {
            if let Ok(val) = json::from_str::<Json>(&cached) {
                return Some(deserialize_tidy_report(&val, true));
            }
        }

        let tmp_yaml = normalize(&slashes(&format!(
            "{}/kaon_tidy_{:016x}.yaml",
            std::env::temp_dir().display(),
            self.key
        )));
        let _ = fs::remove_file(&tmp_yaml);

        let mut cmd = Command::new(&self.exe);
        cmd.arg(format!("--checks={}", self.checks))
            .arg(format!("--export-fixes={tmp_yaml}"))
            .arg("--quiet")
            .arg(&self.file)
            .arg("--")
            .args(&self.args);
        if !self.cwd.is_empty() {
            cmd.current_dir(&self.cwd);
        }
        let stdout = crate::live::output_of(&mut cmd, cancel);
        let fixes = fs::read_to_string(&tmp_yaml).ok().map(|y| parse_tidy_yaml_fixes(&y)).unwrap_or_default();
        let _ = fs::remove_file(&tmp_yaml);

        let report = TidyReport { diagnostics: parse_tidy_diagnostics(&stdout?, &self.file), fixes, from_cache: false };
        sema_cache_put(&self.root, "tidy", self.key, &serialize_tidy_report(&report).to_string());
        Some(report)
    }
}

fn parse_tidy_diagnostics(stdout: &str, file_path: &str) -> Vec<TidyDiagnostic> {
    let norm_target = normalize(&slashes(file_path)).to_ascii_lowercase();
    let mut out = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        // Format: `C:\path\file.cpp:4:12: warning: message [check-name]`
        let Some(idx) = line.find(": warning: ").or_else(|| line.find(": error: ")) else {
            continue;
        };
        let prefix = &line[..idx];
        let rest = &line[idx + 2..];
        let (severity, msg_part) = if let Some(m) = rest.strip_prefix("error: ") {
            (1u8, m)
        } else if let Some(m) = rest.strip_prefix("warning: ") {
            (2u8, m)
        } else {
            continue;
        };
        // Split prefix from right: `<file>:<line>:<col>`
        let mut rparts = prefix.rsplitn(3, ':');
        let Ok(col) = rparts.next().unwrap_or("").parse::<usize>() else { continue };
        let Ok(ln) = rparts.next().unwrap_or("").parse::<usize>() else { continue };
        let fpath = rparts.next().unwrap_or("");
        let nf = normalize(&slashes(fpath)).to_ascii_lowercase();
        if !nf.is_empty() && !norm_target.ends_with(&nf) && !nf.ends_with(&norm_target) {
            continue;
        }
        let (msg, check) = if let Some(lb) = msg_part.rfind('[') {
            if msg_part.ends_with(']') {
                (msg_part[..lb].trim().to_string(), msg_part[lb + 1..msg_part.len() - 1].to_string())
            } else {
                (msg_part.to_string(), "clang-tidy".to_string())
            }
        } else {
            (msg_part.to_string(), "clang-tidy".to_string())
        };
        out.push(TidyDiagnostic {
            line: ln.saturating_sub(1),
            col: col.saturating_sub(1),
            severity,
            check_name: check,
            message: msg,
        });
    }
    out
}

/// Parses `clang-tidy --export-fixes` YAML output with zero external dependencies.
pub fn parse_tidy_yaml_fixes(yaml: &str) -> Vec<TidyFix> {
    let mut fixes = Vec::new();
    let mut cur_check = String::new();
    let mut cur_msg = String::new();
    let mut cur_file = String::new();
    let mut cur_offset: Option<usize> = None;
    let mut cur_len: Option<usize> = None;

    let unquote = |s: &str| -> String {
        let t = s.trim();
        if t.len() >= 2 && ((t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"'))) {
            t[1..t.len() - 1].replace("''", "'").replace("\\n", "\n")
        } else {
            t.to_string()
        }
    };

    for raw in yaml.lines() {
        let t = raw.trim();
        if let Some(v) = t.strip_prefix("- DiagnosticName:").or_else(|| t.strip_prefix("DiagnosticName:")) {
            cur_check = unquote(v);
        } else if let Some(v) = t.strip_prefix("Message:") {
            cur_msg = unquote(v);
        } else if let Some(v) = t.strip_prefix("- FilePath:").or_else(|| t.strip_prefix("FilePath:")) {
            cur_file = normalize(&slashes(&unquote(v)));
            cur_offset = None;
            cur_len = None;
        } else if let Some(v) = t.strip_prefix("FileOffset:").or_else(|| t.strip_prefix("Offset:")) {
            cur_offset = v.trim().parse().ok();
        } else if let Some(v) = t.strip_prefix("Length:") {
            cur_len = v.trim().parse().ok();
        } else if let Some(v) = t.strip_prefix("ReplacementText:") {
            if let (Some(off), Some(len)) = (cur_offset.take(), cur_len.take()) {
                fixes.push(TidyFix {
                    file: cur_file.clone(),
                    offset: off,
                    length: len,
                    replacement: unquote(v),
                    check_name: cur_check.clone(),
                    message: cur_msg.clone(),
                });
            }
        }
    }
    fixes
}

/// Applies non-overlapping `TidyFix` byte-offset replacements to `text` (descending offset order).
pub fn apply_tidy_fixes(text: &str, fixes: &[TidyFix]) -> String {
    let mut sorted: Vec<&TidyFix> = fixes.iter().collect();
    sorted.sort_by(|a, b| b.offset.cmp(&a.offset));
    let mut out = text.to_string();
    let mut last_start = usize::MAX;
    for f in sorted {
        let end = f.offset.saturating_add(f.length);
        if end <= out.len() && end <= last_start && out.is_char_boundary(f.offset) && out.is_char_boundary(end) {
            out.replace_range(f.offset..end, &f.replacement);
            last_start = f.offset;
        }
    }
    out
}

/// Converts a byte offset in `text` to 0-indexed `(line, col)`.
pub fn byte_offset_to_line_col(text: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(text.len());
    let prefix = &text.as_bytes()[..clamped];
    let line = crate::simd::count_byte(prefix, b'\n');
    let col = prefix.iter().rposition(|&b| b == b'\n').map(|i| clamped - i - 1).unwrap_or(clamped);
    (line, col)
}

fn serialize_tidy_report(r: &TidyReport) -> Json {
    let diags: Vec<Json> = r
        .diagnostics
        .iter()
        .map(|d| json!({"l": d.line, "c": d.col, "s": d.severity as u64, "k": d.check_name, "m": d.message}))
        .collect();
    let fixes: Vec<Json> = r
        .fixes
        .iter()
        .map(|f| json!({"f": f.file, "o": f.offset, "n": f.length, "r": f.replacement, "k": f.check_name, "m": f.message}))
        .collect();
    json!({"d": diags, "x": fixes})
}

fn deserialize_tidy_report(val: &Json, from_cache: bool) -> TidyReport {
    let mut diagnostics = Vec::new();
    if let Some(arr) = val["d"].as_array() {
        for v in arr {
            diagnostics.push(TidyDiagnostic {
                line: v["l"].as_u64().unwrap_or(0) as usize,
                col: v["c"].as_u64().unwrap_or(0) as usize,
                severity: v["s"].as_u64().unwrap_or(2) as u8,
                check_name: v["k"].as_str().unwrap_or_default().to_string(),
                message: v["m"].as_str().unwrap_or_default().to_string(),
            });
        }
    }
    let mut fixes = Vec::new();
    if let Some(arr) = val["x"].as_array() {
        for v in arr {
            fixes.push(TidyFix {
                file: v["f"].as_str().unwrap_or_default().to_string(),
                offset: v["o"].as_u64().unwrap_or(0) as usize,
                length: v["n"].as_u64().unwrap_or(0) as usize,
                replacement: v["r"].as_str().unwrap_or_default().to_string(),
                check_name: v["k"].as_str().unwrap_or_default().to_string(),
                message: v["m"].as_str().unwrap_or_default().to_string(),
            });
        }
    }
    TidyReport { diagnostics, fixes, from_cache }
}

// ---------------------------------------------------------------------------
// 4. Exact P1689 C++20/23 Module Dependency Scanning (`clang-scan-deps`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct P1689Rule {
    pub file: String,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
    pub from_cache: bool,
}

/// Invokes `clang-scan-deps -format=p1689` on a C++20/23 file (cached in KCAS v3).
pub fn run_clang_scan_deps(ws: &CppWorkspaceIndex, file_path: &str) -> Option<P1689Rule> {
    let tc = ClangToolchain::discover();
    let scan_exe = tc.clang_scan_deps.as_ref()?;
    let text = fs::read_to_string(file_path).ok()?;
    let (compiler, args, cwd, _) = build_clang_args(ws, file_path);

    let key = cache_key_for(ws, tc, file_path, &text, &args, "p1689-v1");
    if let Some(cached) = sema_cache_get(&ws.root, "p1689", key) {
        if let Ok(val) = json::from_str::<Json>(&cached) {
            return Some(parse_p1689_json(&val, file_path, true));
        }
    }

    let mut cmd = Command::new(scan_exe);
    cmd.args(["-format=p1689", "--", &compiler]);
    for a in &args {
        cmd.arg(a);
    }
    cmd.args(["-c", file_path]);
    if !cwd.is_empty() {
        cmd.current_dir(&cwd);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let val: Json = json::from_str(&s).ok()?;
    sema_cache_put(&ws.root, "p1689", key, &s);
    Some(parse_p1689_json(&val, file_path, false))
}

fn parse_p1689_json(val: &Json, file_path: &str, from_cache: bool) -> P1689Rule {
    let mut provides = Vec::new();
    let mut requires = Vec::new();
    if let Some(rules) = val["rules"].as_array() {
        for r in rules {
            if let Some(ps) = r["provides"].as_array() {
                for p in ps {
                    if let Some(n) = p["logical-name"].as_str() {
                        provides.push(n.to_string());
                    }
                }
            }
            if let Some(rs) = r["requires"].as_array() {
                for req in rs {
                    if let Some(n) = req["logical-name"].as_str() {
                        requires.push(n.to_string());
                    }
                }
            }
        }
    }
    P1689Rule {
        file: normalize(&slashes(file_path)),
        provides,
        requires,
        from_cache,
    }
}

// ---------------------------------------------------------------------------
// 5. ABI / Memory-Layout, Padding & Cache-Line Analyzer (`-fdump-record-layouts`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FieldLayout {
    pub offset: usize,
    pub ty: String,
    pub name: String,
    pub size: usize,
    pub align: usize,
}

#[derive(Clone, Debug)]
pub struct RecordLayout {
    pub name: String,
    pub kind: String,
    pub sizeof_bytes: usize,
    pub alignof_bytes: usize,
    pub fields: Vec<FieldLayout>,
    pub padding_bytes: usize,
    pub cache_lines: usize,
    pub optimal_sizeof: usize,
    pub savings_bytes: usize,
    pub optimal_order: Vec<String>,
    pub from_cache: bool,
}

impl RecordLayout {
    pub fn format_hover(&self) -> String {
        let mut s = format!(
            "**ABI Layout:** `sizeof = {} B`, `alignof = {} B`, `{} cache line(s)`, `{} B padding`",
            self.sizeof_bytes, self.alignof_bytes, self.cache_lines, self.padding_bytes
        );
        if self.savings_bytes > 0 {
            s.push_str(&format!(
                "\n\n**Optimal Packing:** Reordering fields saves **{} B** (`{} -> {} B`): `{}`",
                self.savings_bytes,
                self.sizeof_bytes,
                self.optimal_sizeof,
                self.optimal_order.join(", ")
            ));
        }
        if !self.fields.is_empty() {
            let summary: Vec<String> = self
                .fields
                .iter()
                .take(12)
                .map(|f| format!("+{} {}", f.offset, f.name))
                .collect();
            s.push_str(&format!("\n\n**Offsets:** `{}`", summary.join(", ")));
        }
        s
    }
}

fn estimate_scalar_size_align(ty: &str, max_span: usize, record_align: usize) -> (usize, usize) {
    let t = ty.trim();
    if t.ends_with('*') || t.contains("(*") {
        return (8, 8);
    }
    let (sz, al) = match t {
        "bool" | "char" | "signed char" | "unsigned char" | "int8_t" | "uint8_t" | "std::byte" => (1, 1),
        "short" | "unsigned short" | "int16_t" | "uint16_t" | "char16_t" => (2, 2),
        "int" | "unsigned int" | "float" | "int32_t" | "uint32_t" | "char32_t" => (4, 4),
        "long long" | "unsigned long long" | "double" | "int64_t" | "uint64_t" | "size_t" | "ptrdiff_t" => (8, 8),
        "long" | "unsigned long" => {
            let s = max_span.min(8);
            if s >= 8 { (8, 8) } else { (4, 4) }
        }
        _ => {
            let sz = max_span.max(1);
            let al = if sz >= 16 && record_align >= 16 {
                16
            } else if sz >= 8 && record_align >= 8 {
                8
            } else if sz >= 4 && record_align >= 4 {
                4
            } else if sz >= 2 && record_align >= 2 {
                2
            } else {
                1
            };
            (sz, al)
        }
    };
    (sz.min(max_span.max(1)), al.min(record_align.max(1)))
}

fn collect_top_level_record_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut brace_depth = 0usize;
    let mut prev_template = false;
    for raw in text.lines() {
        let t = raw.trim();
        if t.starts_with("template") {
            prev_template = true;
        }
        if brace_depth == 0
            && !prev_template
            && (t.starts_with("struct ") || t.starts_with("class "))
            && t.contains('{')
        {
            let rest = t.split_once(' ').map(|x| x.1).unwrap_or("").trim();
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
        if !t.starts_with("template") && !t.is_empty() && !t.starts_with("//") {
            prev_template = false;
        }
        for b in t.bytes() {
            if b == b'{' {
                brace_depth += 1;
            } else if b == b'}' {
                brace_depth = brace_depth.saturating_sub(1);
            }
        }
    }
    out
}

/// Queries Clang's exact target-ABI record layouts (`-Xclang -fdump-record-layouts`) for all
/// structs/classes in `file_path` (cached in KCAS v3).
pub fn query_record_layouts(ws: &CppWorkspaceIndex, file_path: &str, text: &str) -> Vec<RecordLayout> {
    let tc = ClangToolchain::discover();
    let Some(clang_pp) = tc.clang_pp.as_ref() else {
        return Vec::new();
    };
    let (_, args, cwd, _) = build_clang_args(ws, file_path);
    let key = cache_key_for(ws, tc, file_path, text, &args, "layout-v1");
    if let Some(cached) = sema_cache_get(&ws.root, "layout", key) {
        return parse_clang_record_layouts(&cached, true);
    }

    let mut probed = text.to_string();
    let names = collect_top_level_record_names(text);
    if !names.is_empty() {
        probed.push_str("\nnamespace __kaon_abi_probe {\n");
        for (idx, n) in names.iter().enumerate() {
            probed.push_str(&format!("constexpr unsigned long long _p_{idx} = sizeof({n});\n"));
        }
        probed.push_str("}\n");
    }

    let mut cmd = Command::new(clang_pp);
    cmd.args(["-x", "c++", "-fsyntax-only", "-Xclang", "-fdump-record-layouts"]);
    if !args.iter().any(|a| a.starts_with("-std=")) {
        cmd.arg("-std=c++23");
    }
    for a in &args {
        if !a.starts_with("-o") && a != "-c" && a != file_path {
            cmd.arg(a);
        }
    }
    let parent = dirname(file_path);
    if !parent.is_empty() {
        cmd.arg(format!("-I{parent}"));
    }
    cmd.arg("-");
    if !cwd.is_empty() {
        cmd.current_dir(&cwd);
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else { return Vec::new(); };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(probed.as_bytes());
    }
    let Ok(out) = child.wait_with_output() else { return Vec::new(); };
    let dump = String::from_utf8_lossy(&out.stdout).into_owned();
    if !dump.contains("Dumping AST Record Layout") {
        return Vec::new();
    }
    sema_cache_put(&ws.root, "layout", key, &dump);
    parse_clang_record_layouts(&dump, false)
}

fn parse_clang_record_layouts(dump: &str, from_cache: bool) -> Vec<RecordLayout> {
    let mut layouts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let lines: Vec<&str> = dump.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].contains("*** Dumping AST Record Layout") {
            i += 1;
            continue;
        }
        i += 1;
        let Some(hdr_line) = lines.get(i) else { break };
        let Some((_, rhs)) = hdr_line.split_once('|') else { i += 1; continue; };
        let rhs_t = rhs.trim();
        let (kind, name) = if let Some(n) = rhs_t.strip_prefix("struct ") {
            ("struct", n.trim())
        } else if let Some(n) = rhs_t.strip_prefix("class ") {
            ("class", n.trim())
        } else {
            i += 1;
            continue;
        };
        let short_name = name.rsplit("::").next().unwrap_or(name).to_string();
        i += 1;

        let mut raw_fields: Vec<(usize, String, String)> = Vec::new();
        let mut sizeof_bytes = 0usize;
        let mut alignof_bytes = 1usize;
        while i < lines.len() && !lines[i].contains("*** Dumping AST Record Layout") {
            let l = lines[i];
            if let Some((lhs, rhs)) = l.split_once('|') {
                let lt = lhs.trim();
                let rt = rhs.trim();
                if rt.starts_with("[sizeof=") {
                    if let Some(sz) = rt
                        .strip_prefix("[sizeof=")
                        .and_then(|r| r.split(',').next())
                        .and_then(|n| n.trim().parse::<usize>().ok())
                    {
                        sizeof_bytes = sz;
                    }
                    if let Some(al_part) = rt.split("align=").nth(1) {
                        if let Some(al) = al_part
                            .split([',', ']'])
                            .next()
                            .and_then(|n| n.trim().parse::<usize>().ok())
                        {
                            alignof_bytes = al.max(1);
                        }
                    }
                } else if !lt.is_empty() && !lt.contains(':') && rhs.starts_with("   ") {
                    if !rt.starts_with('(') && !rt.contains("(base)") && !rt.contains("(primary base)") {
                        if let Ok(off) = lt.parse::<usize>() {
                            if let Some((ty, fname)) = rt.rsplit_once(' ') {
                                let clean_name = fname.trim_end_matches(';').to_string();
                                if !clean_name.is_empty()
                                    && clean_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                                {
                                    raw_fields.push((off, ty.trim().to_string(), clean_name));
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
        if sizeof_bytes == 0 || short_name.starts_with("__") || !seen.insert(short_name.clone()) {
            continue;
        }

        let mut fields = Vec::with_capacity(raw_fields.len());
        for idx in 0..raw_fields.len() {
            let (off, ref ty, ref fname) = raw_fields[idx];
            let next_off = raw_fields.get(idx + 1).map(|x| x.0).unwrap_or(sizeof_bytes);
            let max_span = next_off.saturating_sub(off);
            let (size, align) = estimate_scalar_size_align(ty, max_span, alignof_bytes);
            fields.push(FieldLayout {
                offset: off,
                ty: ty.clone(),
                name: fname.clone(),
                size,
                align,
            });
        }
        let payload: usize = fields.iter().map(|f| f.size).sum();
        let padding_bytes = sizeof_bytes.saturating_sub(payload);
        let cache_lines = sizeof_bytes.div_ceil(64);

        let mut packed = fields.clone();
        packed.sort_by(|a, b| b.align.cmp(&a.align).then_with(|| b.size.cmp(&a.size)));
        let mut cur_off = 0usize;
        for f in &packed {
            let a = f.align.max(1);
            cur_off = cur_off.div_ceil(a) * a;
            cur_off += f.size;
        }
        let optimal_sizeof = if packed.is_empty() {
            sizeof_bytes
        } else {
            let a = alignof_bytes.max(1);
            (cur_off.div_ceil(a) * a).max(1)
        };
        let savings_bytes = sizeof_bytes.saturating_sub(optimal_sizeof);
        let optimal_order = packed.into_iter().map(|f| f.name).collect();

        layouts.push(RecordLayout {
            name: short_name,
            kind: kind.to_string(),
            sizeof_bytes,
            alignof_bytes,
            fields,
            padding_bytes,
            cache_lines,
            optimal_sizeof,
            savings_bytes,
            optimal_order,
            from_cache,
        });
    }
    layouts
}

// ---------------------------------------------------------------------------
// 6. Transitive `#include` Bloat & Fanout Analyzer (`clang++ -H`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct IncludeBloatEntry {
    pub header: String,
    pub transitive_count: usize,
    pub max_depth: usize,
}

/// Runs `clang++ -H -fsyntax-only -std=c++23` (cached in KCAS v3) to rank every direct `#include`
/// by its exact transitive header fanout and depth.
pub fn query_include_bloat(ws: &CppWorkspaceIndex, file_path: &str) -> Vec<IncludeBloatEntry> {
    let tc = ClangToolchain::discover();
    let Some(clang_pp) = tc.clang_pp.as_ref() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(file_path) else { return Vec::new(); };
    let (_, args, cwd, _) = build_clang_args(ws, file_path);
    let key = cache_key_for(ws, tc, file_path, &text, &args, "inc-bloat-v1");
    if let Some(cached) = sema_cache_get(&ws.root, "incbloat", key) {
        return parse_clang_h_output(&cached);
    }

    let mut cmd = Command::new(clang_pp);
    cmd.args(["-H", "-fsyntax-only"]);
    if !args.iter().any(|a| a.starts_with("-std=")) {
        cmd.arg("-std=c++23");
    }
    for a in &args {
        if !a.starts_with("-o") && a != "-c" && a != file_path {
            cmd.arg(a);
        }
    }
    cmd.arg(file_path);
    if !cwd.is_empty() {
        cmd.current_dir(&cwd);
    }
    let Ok(out) = cmd.output() else { return Vec::new(); };
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    sema_cache_put(&ws.root, "incbloat", key, &stderr);
    parse_clang_h_output(&stderr)
}

fn parse_clang_h_output(stderr: &str) -> Vec<IncludeBloatEntry> {
    let mut entries: Vec<IncludeBloatEntry> = Vec::new();
    for line in stderr.lines() {
        let dots = line.bytes().take_while(|&b| b == b'.').count();
        if dots == 0 || !line[dots..].starts_with(' ') {
            continue;
        }
        let hdr = normalize(&slashes(line[dots..].trim()));
        if dots == 1 {
            entries.push(IncludeBloatEntry {
                header: hdr,
                transitive_count: 0,
                max_depth: 1,
            });
        } else if let Some(cur) = entries.last_mut() {
            cur.transitive_count += 1;
            if dots > cur.max_depth {
                cur.max_depth = dots;
            }
        }
    }
    entries.sort_by(|a, b| b.transitive_count.cmp(&a.transitive_count).then_with(|| a.header.cmp(&b.header)));
    entries
}

/// Summary of discovered Clang/LLVM-MinGW tools as a `BTreeMap` for `kaon inspect toolchain` / JSON.
// ---------------------------------------------------------------------------
// 7. Live LLVM Optimization Remarks (SIMD Vectorization & Inlining)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct OptRemark {
    pub line: usize, // 0-based
    pub col: usize,  // 0-based
    pub pass: String,
    pub kind: String, // "passed" | "missed"
    pub message: String,
}

/// Runs `clang++ -S -emit-llvm -O2 -Rpass=loop-vectorize|inline -Rpass-missed=loop-vectorize|inline`
/// (cached in KCAS v3) to surface real LLVM SIMD vectorization and inlining remarks for every loop
/// and callsite in `file_path`.
pub fn query_opt_remarks(ws: &CppWorkspaceIndex, file_path: &str, text: &str) -> Vec<OptRemark> {
    let tc = ClangToolchain::discover();
    let Some(clang_pp) = tc.clang_pp.as_ref() else {
        return Vec::new();
    };
    let (_, args, cwd, _) = build_clang_args(ws, file_path);
    let same_as_disk = fs::read_to_string(file_path).ok().as_deref() == Some(text);
    let ov = if same_as_disk {
        None
    } else {
        crate::live::overlay(&[crate::cpp_index::OpenFile::new(file_path, &std::sync::Arc::from(text))])
    };
    if !same_as_disk && ov.is_none() {
        return Vec::new();
    }
    let key = cache_key_for(ws, tc, file_path, text, &args, "opt-remarks-v1");
    if let Some(cached) = sema_cache_get(&ws.root, "optremarks", key) {
        return parse_opt_remarks(&cached, file_path);
    }

    let null_out = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut check = CheckCmd { compiler: clang_pp.clone(), cwd, ..Default::default() };
    if let Some(ref o) = ov {
        check.add_copies(o);
    }
    let mut cmd = check.command();
    cmd.args([
        "-S",
        "-emit-llvm",
        "-O2",
        "-Rpass=loop-vectorize|inline",
        "-Rpass-missed=loop-vectorize|inline",
        "-o",
        null_out,
    ]);
    if !args.iter().any(|a| a.starts_with("-std=")) {
        cmd.arg("-std=c++23");
    }
    for a in &args {
        if !a.starts_with("-o") && a != "-c" && a != file_path && !a.starts_with("-O") {
            cmd.arg(a);
        }
    }
    cmd.arg(file_path);
    let Ok(out) = cmd.output() else { return Vec::new(); };
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    sema_cache_put(&ws.root, "optremarks", key, &stderr);
    parse_opt_remarks(&stderr, file_path)
}

fn parse_opt_remarks(stderr: &str, file_path: &str) -> Vec<OptRemark> {
    let target_name = slashes(file_path).rsplit('/').next().unwrap_or(file_path).to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in stderr.lines() {
        let Some(rem_idx) = line.find(": remark: ") else { continue };
        let loc = &line[..rem_idx];
        let rest = &line[rem_idx + ": remark: ".len()..];
        let (msg, pass, kind) = if let Some(b_start) = rest.rfind(" [-Rpass") {
            let tag = rest[b_start + 2..].trim_end_matches(']');
            let kind = if tag.starts_with("-Rpass-missed") { "missed" } else { "passed" };
            let pass = tag.split_once('=').map(|(_, p)| p).unwrap_or(tag).to_string();
            (rest[..b_start].trim().to_string(), pass, kind.to_string())
        } else {
            (rest.trim().to_string(), "opt".to_string(), "passed".to_string())
        };
        // Parse `path:line:col` from `loc` (handling Windows `C:\...` drive letters).
        let mut parts = loc.rsplitn(3, ':');
        let Some(col_s) = parts.next() else { continue };
        let Some(line_s) = parts.next() else { continue };
        let Some(file_s) = parts.next() else { continue };
        let Ok(ln) = line_s.trim().parse::<usize>() else { continue };
        let col = col_s.trim().parse::<usize>().unwrap_or(1);
        let fbase = slashes(file_s).rsplit('/').next().unwrap_or(file_s).to_ascii_lowercase();
        if !target_name.is_empty() && fbase != target_name {
            continue;
        }
        let ln0 = ln.saturating_sub(1);
        let col0 = col.saturating_sub(1);
        if seen.insert((ln0, pass.clone(), msg.clone())) {
            out.push(OptRemark { line: ln0, col: col0, pass, kind, message: msg });
        }
    }
    out.sort_by_key(|r| (r.line, r.col));
    out
}

// ---------------------------------------------------------------------------
// 8. Per-TU Compile-Time Flamegraph (`clang++ -ftime-trace`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct TimeTraceHotspot {
    pub category: String, // "header" | "template" | "frontend"
    pub name: String,
    pub total_us: u64,
    pub count: usize,
}

#[derive(Clone, Debug, Default)]
pub struct TimeTraceReport {
    pub total_us: u64,
    pub frontend_us: u64,
    pub top_headers: Vec<TimeTraceHotspot>,
    pub top_templates: Vec<TimeTraceHotspot>,
    pub from_cache: bool,
}

/// Runs `clang++ -fsyntax-only -ftime-trace=<tmp.json>` (cached in KCAS v3) and aggregates
/// compile-time microseconds by `#include` header (`Source`) and template instantiation.
pub fn query_time_trace(ws: &CppWorkspaceIndex, file_path: &str) -> Option<TimeTraceReport> {
    let tc = ClangToolchain::discover();
    let clang_pp = tc.clang_pp.as_ref()?;
    let text = fs::read_to_string(file_path).ok()?;
    let (_, args, cwd, _) = build_clang_args(ws, file_path);
    let key = cache_key_for(ws, tc, file_path, &text, &args, "time-trace-v1");
    if let Some(cached) = sema_cache_get(&ws.root, "timetrace", key) {
        let mut rep = parse_time_trace_json(&cached)?;
        rep.from_cache = true;
        return Some(rep);
    }

    let tmp_dir = normalize(&slashes(&format!(
        "{}/kaon_ttrace_{}_{}",
        std::env::temp_dir().display(),
        std::process::id(),
        key
    )));
    let _ = mkdir(&tmp_dir);
    let trace_path = join(&tmp_dir, "trace.json");

    let null_out = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut cmd = Command::new(clang_pp);
    cmd.args([
        "-S",
        "-emit-llvm",
        "-o",
        null_out,
        &format!("-ftime-trace={trace_path}"),
        "-ftime-trace-granularity=100",
    ]);
    if !args.iter().any(|a| a.starts_with("-std=")) {
        cmd.arg("-std=c++23");
    }
    for a in &args {
        if !a.starts_with("-o") && a != "-c" && a != file_path {
            cmd.arg(a);
        }
    }
    cmd.arg(file_path);
    if !cwd.is_empty() {
        cmd.current_dir(&cwd);
    }
    let _ = cmd.output();
    let raw = fs::read_to_string(&trace_path).ok();
    let _ = fs::remove_dir_all(&tmp_dir);
    let raw = raw?;
    sema_cache_put(&ws.root, "timetrace", key, &raw);
    parse_time_trace_json(&raw)
}

fn parse_time_trace_json(raw: &str) -> Option<TimeTraceReport> {
    let root: Json = json::from_str(raw).ok()?;
    let events = root.get("traceEvents")?.as_array()?;
    let mut rep = TimeTraceReport::default();
    let mut hdrs: HashMap<String, (u64, usize)> = HashMap::new();
    let mut tmpls: HashMap<String, (u64, usize)> = HashMap::new();

    for ev in events {
        let Some(name) = ev.get("name").and_then(|v| v.as_str()) else { continue };
        let dur = ev.get("dur").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
        if dur == 0 {
            continue;
        }
        let detail = ev
            .get("args")
            .and_then(|a| a.get("detail"))
            .and_then(|d| d.as_str())
            .unwrap_or("");
        match name {
            "ExecuteCompiler" => rep.total_us = rep.total_us.max(dur),
            "Frontend" => rep.frontend_us = rep.frontend_us.max(dur),
            "Source" if !detail.is_empty() => {
                let norm = normalize(&slashes(detail));
                let e = hdrs.entry(norm).or_insert((0, 0));
                e.0 += dur;
                e.1 += 1;
            }
            "InstantiateClass" | "InstantiateFunction" | "ParseTemplate" if !detail.is_empty() => {
                let e = tmpls.entry(detail.to_string()).or_insert((0, 0));
                e.0 += dur;
                e.1 += 1;
            }
            _ => {}
        }
    }
    if rep.total_us == 0 {
        rep.total_us = rep.frontend_us;
    }

    let mut top_h: Vec<TimeTraceHotspot> = hdrs
        .into_iter()
        .map(|(name, (total_us, count))| TimeTraceHotspot {
            category: "header".into(),
            name,
            total_us,
            count,
        })
        .collect();
    top_h.sort_by(|a, b| b.total_us.cmp(&a.total_us).then_with(|| a.name.cmp(&b.name)));
    top_h.truncate(20);
    rep.top_headers = top_h;

    let mut top_t: Vec<TimeTraceHotspot> = tmpls
        .into_iter()
        .map(|(name, (total_us, count))| TimeTraceHotspot {
            category: "template".into(),
            name,
            total_us,
            count,
        })
        .collect();
    top_t.sort_by(|a, b| b.total_us.cmp(&a.total_us).then_with(|| a.name.cmp(&b.name)));
    top_t.truncate(20);
    rep.top_templates = top_t;

    Some(rep)
}

// ---------------------------------------------------------------------------
// 9. Path-Sensitive Clang Static Analyzer (`--analyze`) (KCAS-Cached)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct StaticFinding {
    pub line: usize, // 0-based
    pub col: usize,  // 0-based
    pub checker: String,
    pub message: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct StaticAnalysisReport {
    pub findings: Vec<StaticFinding>,
    pub from_cache: bool,
}

/// Runs Clang's path-sensitive symbolic execution engine (`clang++ --analyze -Xanalyzer -analyzer-output=text`)
/// cached in KCAS v3 to detect null dereferences, use-after-free, memory leaks, division by zero, and UB.
pub fn query_static_analysis(ws: &CppWorkspaceIndex, file_path: &str, text: &str) -> Option<StaticAnalysisReport> {
    let tc = ClangToolchain::discover();
    let clang_pp = tc.clang_pp.as_ref()?;
    let (_, args, cwd, _) = build_clang_args(ws, file_path);
    let same_as_disk = fs::read_to_string(file_path).ok().as_deref() == Some(text);
    let ov = if same_as_disk {
        None
    } else {
        crate::live::overlay(&[crate::cpp_index::OpenFile::new(file_path, &std::sync::Arc::from(text))])
    };
    if !same_as_disk && ov.is_none() {
        return None;
    }
    let key = cache_key_for(ws, tc, file_path, text, &args, "static-analysis-v1");
    if let Some(cached) = sema_cache_get(&ws.root, "static", key) {
        return Some(StaticAnalysisReport {
            findings: parse_static_analysis(&cached, file_path),
            from_cache: true,
        });
    }

    let null_out = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut check = CheckCmd { compiler: clang_pp.clone(), cwd, ..Default::default() };
    if let Some(ref o) = ov {
        check.add_copies(o);
    }
    let mut cmd = check.command();
    cmd.args(["--analyze", "-Xanalyzer", "-analyzer-output=text", "-o", null_out]);
    if !args.iter().any(|a| a.starts_with("-std=")) {
        cmd.arg("-std=c++23");
    }
    for a in &args {
        if !a.starts_with("-o") && a != "-c" && a != file_path {
            cmd.arg(a);
        }
    }
    cmd.arg(file_path);
    let out = cmd.output().ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    sema_cache_put(&ws.root, "static", key, &stderr);
    Some(StaticAnalysisReport {
        findings: parse_static_analysis(&stderr, file_path),
        from_cache: false,
    })
}

fn parse_static_analysis(stderr: &str, file_path: &str) -> Vec<StaticFinding> {
    let target_name = slashes(file_path).rsplit('/').next().unwrap_or(file_path).to_ascii_lowercase();
    let mut findings: Vec<StaticFinding> = Vec::new();
    for line in stderr.lines() {
        if let Some(wi) = line.find(": warning: ") {
            let loc = &line[..wi];
            let rest = &line[wi + ": warning: ".len()..];
            let (msg, checker) = if let Some(bi) = rest.rfind(" [") {
                let chk = rest[bi + 2..].trim_end_matches(']').to_string();
                (rest[..bi].trim().to_string(), chk)
            } else {
                (rest.trim().to_string(), "clang-analyzer".to_string())
            };
            let mut parts = loc.rsplitn(3, ':');
            let Some(col_s) = parts.next() else { continue };
            let Some(line_s) = parts.next() else { continue };
            let Some(file_s) = parts.next() else { continue };
            let Ok(ln) = line_s.trim().parse::<usize>() else { continue };
            let col = col_s.trim().parse::<usize>().unwrap_or(1);
            let fbase = slashes(file_s).rsplit('/').next().unwrap_or(file_s).to_ascii_lowercase();
            if !target_name.is_empty() && fbase != target_name {
                continue;
            }
            findings.push(StaticFinding {
                line: ln.saturating_sub(1),
                col: col.saturating_sub(1),
                checker,
                message: msg,
                notes: Vec::new(),
            });
        } else if let Some(ni) = line.find(": note: ") {
            if let Some(last) = findings.last_mut() {
                last.notes.push(line[ni + ": note: ".len()..].trim().to_string());
            }
        }
    }
    findings
}

pub fn toolchain_summary() -> BTreeMap<String, String> {
    let tc = ClangToolchain::discover();
    let mut m = BTreeMap::new();
    m.insert("clang++".into(), tc.clang_pp.clone().unwrap_or_else(|| "(not found)".into()));
    m.insert("clang".into(), tc.clang.clone().unwrap_or_else(|| "(not found)".into()));
    m.insert("clang-tidy".into(), tc.clang_tidy.clone().unwrap_or_else(|| "(not found)".into()));
    m.insert("clang-scan-deps".into(), tc.clang_scan_deps.clone().unwrap_or_else(|| "(not found)".into()));
    m.insert("version".into(), tc.version.clone());
    m.insert("target".into(), tc.target.clone());
    m.insert("llvm_mingw".into(), tc.is_llvm_mingw.to_string());
    m
}

// ---------------------------------------------------------------------------
// Tests (verified directly against system llvm-mingw / Clang 23)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clang_sema_ast_macros_tidy_and_p1689_end_to_end() {
        let tc = ClangToolchain::discover();
        let Some(_) = tc.clang_pp else {
            return; // Gracefully skip on machines without Clang
        };

        let dir = normalize(&slashes(&format!(
            "{}/kaon_clang_sema_test_{}",
            std::env::temp_dir().display(),
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&dir);
        let _ = mkdir(&dir);

        let cpp_path = join(&dir, "demo.cpp");
        let cpp_src = "\
#define KAON_SCALE 42
#ifdef KAON_DISABLED_BRANCH
int dead_code = 0;
#endif
template<typename T>
struct Box { T value; };
int main() {
  auto b = Box<int>{KAON_SCALE};
  int* ptr = 0;
  return b.value + (ptr == nullptr ? 0 : 1);
}
";
        fs::write(&cpp_path, cpp_src).unwrap();

        let mut ws = CppWorkspaceIndex::new(&dir);
        ws.index_workspace();

        // 1. Sema JSON AST: deduces `auto b` -> `Box<int>` and caches in KCAS v3
        let sema1 = query_sema_ast(&ws, &cpp_path, cpp_src).expect("clang++ Sema AST");
        assert!(!sema1.from_cache);
        let b_sym = sema1.symbols.iter().find(|s| s.name == "b").expect("VarDecl `b`");
        assert!(b_sym.qual_type.contains("Box<int>"), "got: {}", b_sym.qual_type);
        assert!(b_sym.is_auto);

        let sema2 = query_sema_ast(&ws, &cpp_path, cpp_src).expect("cached Sema AST");
        assert!(sema2.from_cache);

        // 2. Macro expansion + inactive `#ifdef` branch detection
        let macros = query_macros_and_branches(&ws, &cpp_path, cpp_src).expect("clang++ -E -dM");
        assert!(macros.defines.get("KAON_SCALE").is_some_and(|v| v.contains("42")));
        assert_eq!(macros.inactive_ranges.len(), 1);
        assert_eq!(macros.inactive_ranges[0].start_line, 2);
        assert_eq!(macros.inactive_ranges[0].end_line, 2);

        // 3. Clang-Tidy + YAML fix-its (`int* ptr = 0;` -> `int* ptr = nullptr;`)
        if tc.clang_tidy.is_some() {
            let tidy = run_clang_tidy(&ws, &cpp_path, Some("-*,modernize-use-nullptr"))
                .expect("clang-tidy report");
            assert!(!tidy.fixes.is_empty(), "expected modernize-use-nullptr fix-it");
            let fixed = apply_tidy_fixes(cpp_src, &tidy.fixes);
            assert!(fixed.contains("int* ptr = nullptr;"), "fixed:\n{fixed}");
        }

        // 4. Exact P1689 C++23 module dependency scan via `clang-scan-deps`
        if tc.clang_scan_deps.is_some() {
            let mod_path = join(&dir, "math.cppm");
            fs::write(&mod_path, "export module kaon.math;\nexport int add(int a, int b) { return a + b; }\n").unwrap();
            let rule = run_clang_scan_deps(&ws, &mod_path).expect("clang-scan-deps P1689");
            assert!(rule.provides.iter().any(|m| m == "kaon.math"), "provides: {:?}", rule.provides);
        }

        // 5. Clang ABI record layout, padding, cache-line & optimal packing analyzer
        let abi_path = join(&dir, "packet.hpp");
        let abi_src = "struct Packet { unsigned char tag; unsigned long long id; unsigned char flags; int count; };\n";
        fs::write(&abi_path, abi_src).unwrap();
        let layouts = query_record_layouts(&ws, &abi_path, abi_src);
        let pkt = layouts.iter().find(|l| l.name == "Packet").expect("Packet ABI layout");
        assert_eq!(pkt.sizeof_bytes, 24);
        assert_eq!(pkt.alignof_bytes, 8);
        assert_eq!(pkt.optimal_sizeof, 16);
        assert_eq!(pkt.savings_bytes, 8);
        assert_eq!(pkt.cache_lines, 1);

        // 6. Transitive `#include` bloat analyzer (`clang++ -H`)
        let inc_path = join(&dir, "inc_test.cpp");
        let inc_hdr = join(&dir, "leaf.hpp");
        fs::write(&inc_hdr, "inline int leaf_val() { return 7; }\n").unwrap();
        fs::write(&inc_path, "#include \"leaf.hpp\"\nint main() { return leaf_val(); }\n").unwrap();
        let bloat = query_include_bloat(&ws, &inc_path);
        assert!(bloat.iter().any(|e| e.header.ends_with("leaf.hpp")), "bloat: {:?}", bloat);

        // 7. Live LLVM optimization remarks (SIMD vectorization + inlining)
        let simd_path = join(&dir, "simd_test.cpp");
        let simd_src = "\
static inline int add1(int x) { return x + 1; }
void saxpy(float* __restrict a, const float* __restrict b, int n) {
  for (int i = 0; i < n; ++i) {
    a[i] = a[i] * 2.0f + b[i];
  }
}
int call_add(int v) { return add1(v); }
";
        fs::write(&simd_path, simd_src).unwrap();
        let remarks = query_opt_remarks(&ws, &simd_path, simd_src);
        assert!(
            remarks.iter().any(|r| r.pass.contains("loop-vectorize") || r.pass.contains("inline")),
            "expected LLVM vectorize/inline remarks, got: {:?}",
            remarks
        );

        // 8. Per-TU compile-time flamegraph (`-ftime-trace`)
        let trace1 = query_time_trace(&ws, &inc_path).expect("clang++ -ftime-trace");
        assert!(trace1.total_us > 0, "expected positive compile time");
        assert!(!trace1.from_cache);
        let trace2 = query_time_trace(&ws, &inc_path).expect("cached -ftime-trace");
        assert!(trace2.from_cache);

        // 9. Path-sensitive Clang Static Analyzer (`--analyze`) + KCAS cache
        let sa_path = join(&dir, "null_bug.cpp");
        let sa_src = "int crash(bool flag) {\n  int* p = nullptr;\n  if (flag) {\n    return *p;\n  }\n  return 0;\n}\n";
        fs::write(&sa_path, sa_src).unwrap();
        let sa1 = query_static_analysis(&ws, &sa_path, sa_src).expect("clang++ --analyze");
        assert!(!sa1.from_cache);
        assert!(
            sa1.findings.iter().any(|f| f.message.to_ascii_lowercase().contains("null")),
            "expected null dereference finding, got: {:?}",
            sa1.findings
        );
        let sa2 = query_static_analysis(&ws, &sa_path, sa_src).expect("cached --analyze");
        assert!(sa2.from_cache);

        let _ = fs::remove_dir_all(&dir);
    }
}
