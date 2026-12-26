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
use crate::util::{dirname, is_file, join, mkdir, normalize, slashes, which};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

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
        for env_key in ["KAON_LLVM_DIR", "LLVM_MINGW_DIR", "LLVM_DIR"] {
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
            for cand in ["/usr/local/bin", "/usr/bin", "/opt/homebrew/opt/llvm/bin"] {
                if Path::new(cand).is_dir() {
                    search_dirs.push(cand.to_string());
                }
            }
        }

        let find_tool = |name: &str| -> Option<String> {
            let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
            // Prefer explicit env/PATH first, then auto-discovered llvm-mingw / LLVM dirs.
            if let Some(p) = which(name) {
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
/// header compilation context, `-std=c++23` default, and precompiled `.pcm` module flags).
fn build_clang_args(
    ws: &CppWorkspaceIndex,
    file_path: &str,
    include_pcm: bool,
) -> (String, Vec<String>, String, &'static str) {
    let tc = ClangToolchain::discover();
    let lower = file_path.to_ascii_lowercase();
    let is_c = lower.ends_with(".c");
    let is_header = lower.ends_with(".h")
        || lower.ends_with(".hpp")
        || lower.ends_with(".hh")
        || lower.ends_with(".hxx");
    let cc = ws.compile_cmd_for(file_path);

    let compiler = if let Some(entry) = cc {
        if entry.compiler.to_ascii_lowercase().contains("clang") {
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
        for a in &entry.args {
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

    if include_pcm && !is_c {
        args.extend(crate::clice_cli::ensure_module_pcms(ws, file_path));
    }

    (compiler, args, cwd, lang_flag)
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

    let (compiler, args, cwd, lang_flag) = build_clang_args(ws, file_path, true);
    let key = cache_key_for(ws, tc, file_path, text, &args, "ast-v2");

    if let Some(cached) = sema_cache_get(&ws.root, "ast", key) {
        if let Ok(val) = json::from_str::<Json>(&cached) {
            return Some(SemaInfo {
                symbols: deserialize_sema_symbols(&val),
                from_cache: true,
            });
        }
    }

    let mut cmd = Command::new(&compiler);
    cmd.args(["-Xclang", "-ast-dump=json", "-fsyntax-only", "-fno-color-diagnostics"]);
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
    if out.stdout.is_empty() {
        return None;
    }

    let root_val: Json = json::from_str(&String::from_utf8_lossy(&out.stdout)).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let mut symbols = Vec::new();
    let mut cur_file = String::new();
    let mut cur_line: usize = 0;
    extract_ast_nodes(&root_val, &lines, &mut cur_file, &mut cur_line, &mut symbols);

    // Persist compact symbol table to KCAS v3 cache (orders of magnitude smaller than raw Clang AST)
    let serialized = serialize_sema_symbols(&symbols).to_string();
    sema_cache_put(&ws.root, "ast", key, &serialized);

    Some(SemaInfo { symbols, from_cache: false })
}

fn extract_ast_nodes(
    node: &Json,
    lines: &[&str],
    cur_file: &mut String,
    cur_line: &mut usize,
    out: &mut Vec<SemaSymbol>,
) {
    // Clang JSON AST uses sticky `file` and `line` inside `loc` / `range.begin`
    let loc = &node["loc"];
    if let Some(f) = loc["file"].as_str().or_else(|| node["range"]["begin"]["file"].as_str()) {
        *cur_file = f.to_string();
    }
    if let Some(l) = loc["line"].as_u64().or_else(|| node["range"]["begin"]["line"].as_u64()) {
        *cur_line = l as usize;
    }

    let in_main = cur_file.is_empty() || cur_file == "<stdin>" || cur_file == "-";
    let kind = node["kind"].as_str().unwrap_or_default();

    if in_main && *cur_line > 0 {
        let interesting = matches!(
            kind,
            "VarDecl"
                | "ParmVarDecl"
                | "FieldDecl"
                | "BindingDecl"
                | "FunctionDecl"
                | "CXXMethodDecl"
                | "FunctionTemplateDecl"
                | "TypeAliasDecl"
                | "TypedefDecl"
                | "ConceptDecl"
                | "CXXRecordDecl"
                | "ClassTemplateSpecializationDecl"
        );
        if interesting {
            if let Some(name) = node["name"].as_str() {
                if !name.is_empty() && !name.starts_with("__") {
                    let qual = node["type"]["qualType"].as_str().unwrap_or_default();
                    let desug = node["type"]["desugaredQualType"].as_str().map(String::from);
                    let ln0 = cur_line.saturating_sub(1);
                    let col1 = loc["col"]
                        .as_u64()
                        .or_else(|| node["range"]["begin"]["col"].as_u64())
                        .unwrap_or(1) as usize;
                    let col0 = col1.saturating_sub(1);
                    let line_txt = lines.get(ln0).copied().unwrap_or("");
                    let is_auto = kind == "VarDecl"
                        && (line_txt.contains("auto ")
                            || line_txt.contains("auto&")
                            || line_txt.contains("auto*")
                            || line_txt.contains("decltype(auto)"));
                    let qt = if !qual.is_empty() {
                        qual.to_string()
                    } else if kind == "ConceptDecl" {
                        format!("concept {name}")
                    } else if kind == "CXXRecordDecl" || kind == "ClassTemplateSpecializationDecl" {
                        format!("class {name}")
                    } else {
                        String::new()
                    };
                    if !qt.is_empty() {
                        let constexpr_val = if kind == "VarDecl" {
                            extract_const_eval(node)
                        } else {
                            None
                        };
                        out.push(SemaSymbol {
                            name: name.to_string(),
                            kind: kind.to_string(),
                            line: ln0,
                            col: col0,
                            end_col: col0 + name.len(),
                            qual_type: qt,
                            desugared_type: desug,
                            constexpr_val,
                            is_auto,
                            is_template_spec: kind == "ClassTemplateSpecializationDecl",
                        });
                    }
                }
            }
        }
    }

    if let Some(inner) = node["inner"].as_array() {
        for child in inner {
            extract_ast_nodes(child, lines, cur_file, cur_line, out);
        }
    }
}

fn extract_const_eval(node: &Json) -> Option<String> {
    if let Some(v) = node["value"].as_str() {
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if let Some(b) = node["value"].as_bool() {
        return Some(b.to_string());
    }
    if let Some(inner) = node["inner"].as_array() {
        for c in inner {
            let k = c["kind"].as_str().unwrap_or_default();
            if matches!(k, "ConstantExpr" | "IntegerLiteral" | "FloatingLiteral" | "CXXBoolLiteralExpr" | "StringLiteral" | "ImplicitCastExpr") {
                if let Some(v) = extract_const_eval(c) {
                    return Some(v);
                }
            }
        }
    }
    None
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

    let (compiler, args, cwd, lang_flag) = build_clang_args(ws, file_path, false);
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

    let mut defines = HashMap::new();
    for line in raw_dm.0.lines() {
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
    Some(MacroInfo {
        defines,
        inactive_ranges,
        from_cache: raw_dm.1,
    })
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
        } else if d.starts_with("else") && d[4..].trim().is_empty() {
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
    let tc = ClangToolchain::discover();
    let tidy_exe = tc.clang_tidy.as_ref()?;
    let text = fs::read_to_string(file_path).ok()?;
    let (_, args, cwd, _) = build_clang_args(ws, file_path, false);

    let checks_str = checks.unwrap_or("bugprone-*,modernize-use-nullptr,modernize-use-override,performance-*");
    let key = cache_key_for(ws, tc, file_path, &text, &args, &format!("tidy-v1:{checks_str}"));

    if let Some(cached) = sema_cache_get(&ws.root, "tidy", key) {
        if let Ok(val) = json::from_str::<Json>(&cached) {
            return Some(deserialize_tidy_report(&val, true));
        }
    }

    let tmp_yaml = normalize(&slashes(&format!(
        "{}/kaon_tidy_{:016x}.yaml",
        std::env::temp_dir().display(),
        key
    )));
    let _ = fs::remove_file(&tmp_yaml);

    let mut cmd = Command::new(tidy_exe);
    cmd.arg(format!("--checks={checks_str}"))
        .arg(format!("--export-fixes={tmp_yaml}"))
        .arg("--quiet")
        .arg(file_path)
        .arg("--");
    for a in &args {
        cmd.arg(a);
    }
    if !cwd.is_empty() {
        cmd.current_dir(&cwd);
    }
    let out = cmd.output().ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let diagnostics = parse_tidy_diagnostics(&stdout, file_path);
    let fixes = fs::read_to_string(&tmp_yaml)
        .ok()
        .map(|y| parse_tidy_yaml_fixes(&y))
        .unwrap_or_default();
    let _ = fs::remove_file(&tmp_yaml);

    let report = TidyReport { diagnostics, fixes, from_cache: false };
    sema_cache_put(&ws.root, "tidy", key, &serialize_tidy_report(&report).to_string());
    Some(report)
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
        if (t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')) {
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
    let prefix = &text[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count();
    let col = prefix.rfind('\n').map(|i| clamped - i - 1).unwrap_or(clamped);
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
    let (compiler, args, cwd, _) = build_clang_args(ws, file_path, false);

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

/// Summary of discovered Clang/LLVM-MinGW tools as a `BTreeMap` for `kaon inspect toolchain` / JSON.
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

        let _ = fs::remove_dir_all(&dir);
    }
}
