//! Zero-dependency Polyglot LSP 3.18 Server + Single-Process Multi-Client Daemon.
//!
//! Serves BOTH C/C++/ObjC/Headers (replacing `clice`/`clangd`) AND `kaon.build`/`meson.build`:
//! - **LSP 3.18**: `positionEncoding` negotiation (`utf-8`/`utf-16`/`utf-32`), incremental sync (`2`),
//!   Pull Diagnostics (`textDocument/diagnostic` & `workspace/diagnostic` with `resultId` caching),
//!   Semantic Tokens (`full` + `range`), Inlay Hints, Call Hierarchy, Type Hierarchy, Document
//!   Highlight, Folding Ranges, Declaration/Definition/TypeDefinition/Implementation, PrepareRename +
//!   Rename, Code Actions (Sort `#include`s / Format), Range & Full Formatting, Inline Completion
//!   (3.18), Workspace Folders, and `$/cancelRequest`.
//! - **One process, many clients**:
//!   - `kaon lsp` — single-client stdio (default)
//!   - `kaon lsp --listen 127.0.0.1:PORT` — one resident process serving N concurrent clients
//!     sharing `Arc<RwLock<SharedHub>>` (parallel `CppWorkspaceIndex` + content-hashed diagnostics)
//!   - `kaon lsp --connect 127.0.0.1:PORT` — stdio-to-TCP proxy for stdio-only editors
//!   - `kaon lsp --daemon [--port PORT]` — auto-spawns or attaches to the local shared daemon

use crate::cas::fnv1a_64;
use crate::cpp_index::{
    CppSymbol, CppWorkspaceIndex, SEMANTIC_TOKEN_MODIFIERS, SEMANTIC_TOKEN_TYPES, SYM_CLASS,
    SYM_ENUM, SYM_FUNCTION, SYM_METHOD, SYM_NAMESPACE, SYM_STRUCT, compute_folding_ranges,
    compute_selection_ranges,
};
use crate::fmt::{CppStyle, format_cpp, format_source, is_cpp_file};
use crate::json;
use crate::json::Value as Json;
use crate::parse::{self, Expr, ExprKind, Stmt};
use crate::util::{dirname, is_file, join, mkdir, normalize, slashes, which};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

const BUILTIN_DOCS: &[(&str, &str)] = &[
    ("project", "`project(name, languages..., version:, default_options:, kaon_version:)` — Declares the project root and default build options."),
    ("executable", "`executable(name, sources..., dependencies:, include_dirs:, link_with:, cpp_args:)` — Builds a native executable target."),
    ("library", "`library(name, sources..., ...)` — Builds a shared, static, or both library according to `-Ddefault_library`."),
    ("static_library", "`static_library(name, sources..., ...)` — Builds a static archive (`.a` / `.lib`)."),
    ("shared_library", "`shared_library(name, sources..., ...)` — Builds a shared library (`.so` / `.dll` / `.dylib`)."),
    ("both_libraries", "`both_libraries(name, sources..., ...)` — Builds static and shared libraries with zero double-compilation object reuse."),
    ("custom_target", "`custom_target(name, input:, output:, command:, depend_env:, build_by_default:)` — Runs a custom build step; supports Kaon's `depend_env`."),
    ("generator", "`generator(exe, output:, arguments:)` — Defines a reusable code-generation template invoked via `gen.process(...)`."),
    ("dependency", "`dependency(name, required:, version:, static:)` — Finds an external or subproject dependency."),
    ("declare_dependency", "`declare_dependency(include_directories:, link_with:, dependencies:, compile_args:)` — Exports an internal dependency object."),
    ("subdir", "`subdir(dir_name)` — Evaluates `kaon.build` (or `meson.build`) in a child directory."),
    ("subproject", "`subproject(name, default_options:, required:)` — Loads a subproject from `subprojects/`."),
    ("test", "`test(name, exe, args:, suite:, env:, timeout:, should_fail:)` — Registers a unit test executed by `kaon test`."),
    ("benchmark", "`benchmark(name, exe, args:, suite:)` — Registers a benchmark executed by `kaon test --benchmark`."),
    ("add_test_setup", "`add_test_setup(name, env:, exe_wrapper:, timeout_multiplier:, is_default:)` — Registers a named test environment setup."),
    ("add_project_arguments", "`add_project_arguments(args..., language:)` — Adds compiler flags to all targets in the current project."),
    ("add_project_dependencies", "`add_project_dependencies(deps..., language:)` — Applies dependencies to all targets in the current project."),
    ("include_directories", "`include_directories(dirs..., is_system:)` — Creates an include-directory object."),
    ("configure_file", "`configure_file(input:, output:, configuration:)` — Generates a configured header or file."),
    ("option", "`option(name, type:, value:, choices:, description:)` — Declares a project option in `kaon.options` / `meson.options`."),
    ("get_option", "`get_option(name)` — Returns the current value of a built-in or project option."),
    ("import", "`import(module_name)` — Imports a built-in module (`fs`, `pkgconfig`, `python`, `rust`, `windows`)."),
    ("find_program", "`find_program(names..., required:)` — Locates an executable tool on `PATH`."),
    ("summary", "`summary(dict, section:)` — Prints a formatted configuration summary table."),
];

const COMMON_KWARGS: &[&str] = &[
    "sources", "dependencies", "include_dirs", "include_directories", "link_with", "link_whole",
    "c_args", "cpp_args", "link_args", "rust_args", "default_options", "build_by_default",
    "required", "version", "language", "command", "input", "output", "depend_env", "capture",
    "feed", "suite", "env", "timeout", "workdir", "should_fail", "is_parallel", "priority",
    "cpp_pch", "c_pch", "objects", "install", "kaon_version", "meson_version",
];

const CPP_KEYWORDS: &[&str] = &[
    "alignas", "alignof", "and", "and_eq", "auto", "bitand", "bitor", "bool", "break", "case",
    "catch", "char", "char8_t", "char16_t", "char32_t", "class", "co_await", "co_return",
    "co_yield", "compl", "concept", "const", "const_cast", "consteval", "constexpr", "constinit",
    "continue", "decltype", "default", "delete", "do", "double", "dynamic_cast", "else", "enum",
    "explicit", "export", "extern", "false", "final", "float", "for", "friend", "if", "import",
    "inline", "int", "long", "module", "mutable", "namespace", "new", "noexcept", "not", "not_eq",
    "nullptr", "operator", "or", "or_eq", "override", "private", "protected", "public",
    "reinterpret_cast", "requires", "return", "short", "signed", "sizeof", "static",
    "static_assert", "static_cast", "struct", "switch", "template", "this", "thread_local",
    "throw", "true", "try", "typedef", "typeid", "typename", "union", "unsigned", "using",
    "virtual", "void", "volatile", "wchar_t", "while", "xor", "xor_eq",
];

// ---------------------------------------------------------------------------
// LSP 3.18 Position Encoding & Incremental Text Sync
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl PositionEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
        }
    }

    pub fn negotiate(client_encodings: Option<&Vec<Json>>) -> Self {
        let Some(list) = client_encodings else {
            return Self::Utf16;
        };
        for v in list {
            if let Some(s) = v.as_str() {
                match s {
                    "utf-8" => return Self::Utf8,
                    "utf-16" => return Self::Utf16,
                    "utf-32" => return Self::Utf32,
                    _ => {}
                }
            }
        }
        Self::Utf16
    }
}

fn col_to_byte_offset(line: &str, col: usize, enc: PositionEncoding) -> usize {
    match enc {
        PositionEncoding::Utf8 => col.min(line.len()),
        PositionEncoding::Utf16 => {
            let mut units = 0usize;
            for (b_idx, ch) in line.char_indices() {
                if units >= col {
                    return b_idx;
                }
                units += ch.len_utf16();
            }
            line.len()
        }
        PositionEncoding::Utf32 => {
            line.char_indices().nth(col).map_or(line.len(), |(b, _)| b)
        }
    }
}

fn line_col_to_byte_index(text: &str, target_line: usize, col: usize, enc: PositionEncoding) -> usize {
    let mut byte_pos = 0usize;
    for (ln, seg) in text.split('\n').enumerate() {
        if ln == target_line {
            let clean = seg.strip_suffix('\r').unwrap_or(seg);
            return byte_pos + col_to_byte_offset(clean, col, enc);
        }
        byte_pos += seg.len() + 1;
    }
    text.len()
}

/// Applies an LSP 3.18 incremental `TextDocumentContentChangeEvent` range edit.
pub fn apply_incremental_change(
    text: &str,
    start_line: usize,
    start_col: usize,
    end_line: usize,
    end_col: usize,
    replacement: &str,
    enc: PositionEncoding,
) -> String {
    let s = line_col_to_byte_index(text, start_line, start_col, enc).min(text.len());
    let e = line_col_to_byte_index(text, end_line, end_col, enc).clamp(s, text.len());
    let mut out = String::with_capacity(text.len() - (e - s) + replacement.len());
    out.push_str(&text[..s]);
    out.push_str(replacement);
    out.push_str(&text[e..]);
    out
}

// ---------------------------------------------------------------------------
// Shared Multi-Client Workspace Hub (One Process, Many Clients)
// ---------------------------------------------------------------------------

pub struct SharedHub {
    /// Multi-root indexed C/C++ workspaces keyed by normalized root path ("" for ad-hoc files).
    pub workspaces: HashMap<String, CppWorkspaceIndex>,
    /// Shared content-hashed diagnostics cache: `(norm_path, content_hash) -> (result_id, diags)`.
    pub diag_cache: HashMap<(String, u64), (String, Vec<Json>)>,
    pub enable_compiler_diag: bool,
    pub active_clients: AtomicUsize,
}

impl Default for SharedHub {
    fn default() -> Self {
        let mut workspaces = HashMap::new();
        workspaces.insert(String::new(), CppWorkspaceIndex::default());
        Self {
            workspaces,
            diag_cache: HashMap::new(),
            enable_compiler_diag: true,
            active_clients: AtomicUsize::new(0),
        }
    }
}

impl SharedHub {
    pub fn ensure_workspace(&mut self, root: &str) {
        let norm = normalize(&slashes(root));
        if norm.is_empty() || self.workspaces.contains_key(&norm) {
            return;
        }
        let mut ws = CppWorkspaceIndex::new(&norm);
        let _ = ws.index_workspace_resumable(true);
        self.workspaces.insert(norm, ws);
    }

    pub fn workspace_key_for(&self, file_path: &str, client_roots: &[String]) -> String {
        let norm = normalize(&slashes(file_path));
        // Longest matching root wins.
        let mut best: Option<&str> = None;
        for r in client_roots.iter().map(String::as_str).chain(self.workspaces.keys().map(String::as_str)) {
            if !r.is_empty() && norm.starts_with(r) && self.workspaces.contains_key(r) {
                if best.is_none_or(|b| r.len() > b.len()) {
                    best = Some(r);
                }
            }
        }
        best.unwrap_or("").to_string()
    }

    pub fn update_file(&mut self, file_path: &str, text: &str, client_roots: &[String]) {
        let key = self.workspace_key_for(file_path, client_roots);
        if let Some(ws) = self.workspaces.get_mut(&key) {
            ws.update_file(file_path, text);
        }
    }

    /// Computes or returns cached `(result_id, diagnostics)` for a file + buffer.
    pub fn diagnostics_for(&mut self, uri: &str, text: &str, client_roots: &[String]) -> (String, Vec<Json>) {
        let path = uri_to_path(uri);
        let h = fnv1a_64(text.as_bytes());
        let cache_key = (path.clone(), h);
        if let Some(cached) = self.diag_cache.get(&cache_key) {
            return cached.clone();
        }
        let diags = if is_cpp_file(&path) {
            if self.enable_compiler_diag {
                let ws_key = self.workspace_key_for(&path, client_roots);
                if let Some(ws) = self.workspaces.get(&ws_key) {
                    run_cpp_diagnostics(&path, text, ws)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        } else {
            analyze_document(uri, text)
        };
        let result_id = format!("{h:016x}");
        self.diag_cache.insert(cache_key, (result_id.clone(), diags.clone()));
        (result_id, diags)
    }
}

/// Per-client session state (lightweight; multiple concurrent sessions share one `Arc<RwLock<SharedHub>>`).
pub struct ClientSession {
    pub docs: HashMap<String, String>,
    pub roots: Vec<String>,
    pub encoding: PositionEncoding,
    pub shutdown: bool,
    pub cancelled: HashSet<String>,
}

impl Default for ClientSession {
    fn default() -> Self {
        Self {
            docs: HashMap::new(),
            roots: Vec::new(),
            encoding: PositionEncoding::Utf16,
            shutdown: false,
            cancelled: HashSet::new(),
        }
    }
}

pub fn uri_to_path(uri: &str) -> String {
    let raw = uri.strip_prefix("file:///").or_else(|| uri.strip_prefix("file://")).unwrap_or(uri);
    let decoded = raw.replace("%20", " ").replace("%3A", ":").replace("%3a", ":");
    if cfg!(windows) {
        normalize(&slashes(&decoded))
    } else if decoded.starts_with('/') {
        normalize(&decoded)
    } else {
        normalize(&format!("/{decoded}"))
    }
}

pub fn path_to_uri(path: &str) -> String {
    let p = slashes(path).replace(' ', "%20");
    if p.starts_with('/') {
        format!("file://{p}")
    } else {
        format!("file:///{p}")
    }
}

fn read_lsp_message<R: BufRead>(reader: &mut R) -> Option<String> {
    let mut content_len: Option<usize> = None;
    loop {
        let mut header = String::new();
        let n = reader.read_line(&mut header).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("Content-Length") {
                content_len = v.trim().parse().ok();
            }
        }
    }
    let len = content_len?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    String::from_utf8(body).ok()
}

fn write_lsp_message<W: Write>(writer: &mut W, msg: &Json) {
    let body = msg.to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body);
    let _ = writer.flush();
}

// ---------------------------------------------------------------------------
// Live C/C++ Compiler Diagnostics (`clang++` / `clang -fsyntax-only`)
// ---------------------------------------------------------------------------

pub fn run_cpp_diagnostics(file_path: &str, text: &str, cpp: &CppWorkspaceIndex) -> Vec<Json> {
    let lower = file_path.to_ascii_lowercase();
    let is_c = lower.ends_with(".c");
    let is_header = lower.ends_with(".h") || lower.ends_with(".hpp") || lower.ends_with(".hh") || lower.ends_with(".hxx");
    let lang_flag = if is_c {
        "c"
    } else if is_header {
        if lower.ends_with(".h") && cpp.compile_cmd_for(file_path).is_some_and(|c| c.compiler.ends_with("clang") || c.compiler.ends_with("gcc")) {
            "c-header"
        } else {
            "c++-header"
        }
    } else {
        "c++"
    };

    let tc = crate::clang_sema::ClangToolchain::discover();
    let cc = cpp.compile_cmd_for(file_path);
    let compiler = if let Some(entry) = cc {
        entry.compiler.clone()
    } else if is_c {
        if let Some(ref c) = tc.clang {
            c.clone()
        } else if which("gcc").is_some() {
            "gcc".into()
        } else {
            return Vec::new();
        }
    } else if let Some(ref cpp_bin) = tc.clang_pp {
        cpp_bin.clone()
    } else if which("g++").is_some() {
        "g++".into()
    } else {
        return Vec::new();
    };

    let prog = crate::util::program_path(&compiler);
    let mut cmd = Command::new(&prog);
    cmd.arg("-fsyntax-only")
        .arg("-fno-color-diagnostics")
        .arg("-fno-caret-diagnostics");

    let file_dir = dirname(file_path);
    if !file_dir.is_empty() {
        cmd.arg(format!("-I{file_dir}"));
    }

    if let Some(entry) = cc {
        for a in &entry.args {
            if !a.ends_with(".c") && !a.ends_with(".cpp") && !a.ends_with(".cc") && !a.ends_with(".cxx") {
                cmd.arg(a);
            }
        }
        if !is_c && entry.std_flag.is_none() {
            cmd.arg("-std=c++23");
        }
        if !entry.directory.is_empty() && std::path::Path::new(&entry.directory).is_dir() {
            cmd.current_dir(&entry.directory);
        }
    } else if !is_c {
        cmd.arg("-std=c++23");
    }
    if !is_c {
        for flag in crate::clice_cli::ensure_module_pcms(cpp, file_path) {
            cmd.arg(flag);
        }
    }

    cmd.args(["-x", lang_flag, "-"]);
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());

    let Ok(mut child) = cmd.spawn() else {
        return Vec::new();
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return Vec::new();
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut diags = parse_compiler_diagnostics(&stderr);
    if let Some(macros) = crate::clang_sema::query_macros_and_branches(cpp, file_path, text) {
        for r in macros.inactive_ranges {
            diags.push(json!({
                "range": {
                    "start": {"line": r.start_line, "character": 0},
                    "end": {"line": r.end_line, "character": 1000}
                },
                "severity": 4,
                "tags": [1],
                "source": "kaon-pp",
                "message": format!("Inactive preprocessor branch ({})", r.reason)
            }));
        }
    }
    diags
}

pub fn parse_compiler_diagnostics(stderr: &str) -> Vec<Json> {
    let mut diags = Vec::new();
    for raw in stderr.lines() {
        let line = raw.trim();
        let rest = if let Some(r) = line.strip_prefix("<stdin>:") {
            r
        } else if let Some(r) = line.strip_prefix("-:") {
            r
        } else {
            continue;
        };
        let mut parts = rest.splitn(4, ':');
        let Ok(ln) = parts.next().unwrap_or("").trim().parse::<usize>() else { continue };
        let Ok(col) = parts.next().unwrap_or("").trim().parse::<usize>() else { continue };
        let sev_str = parts.next().unwrap_or("").trim();
        let msg = parts.next().unwrap_or("").trim();
        if msg.is_empty() {
            continue;
        }
        let severity = match sev_str {
            "error" | "fatal error" => 1,
            "warning" => 2,
            "note" => 3,
            _ => continue,
        };
        let l0 = ln.saturating_sub(1);
        let c0 = col.saturating_sub(1);
        diags.push(json!({
            "range": {
                "start": {"line": l0, "character": c0},
                "end": {"line": l0, "character": c0 + 1}
            },
            "severity": severity,
            "source": "kaon-cpp",
            "message": msg
        }));
    }
    diags
}

// ---------------------------------------------------------------------------
// Build File Diagnostics & Symbols
// ---------------------------------------------------------------------------

pub fn analyze_document(uri: &str, text: &str) -> Vec<Json> {
    let mut diags = Vec::new();
    let stmts = match parse::parse(text) {
        Ok(s) => s,
        Err(e) => {
            let line = e.line.saturating_sub(1);
            diags.push(json!({
                "range": {
                    "start": {"line": line, "character": 0},
                    "end": {"line": line, "character": 80}
                },
                "severity": 1,
                "source": "kaon-lsp",
                "message": e.msg
            }));
            return diags;
        }
    };

    let doc_dir = dirname(&uri_to_path(uri)).to_string();
    if !doc_dir.is_empty() && std::path::Path::new(&doc_dir).is_dir() {
        check_stmts_paths(&stmts, &doc_dir, &mut diags);
    }
    diags
}

fn check_stmts_paths(stmts: &[Stmt], dir: &str, diags: &mut Vec<Json>) {
    for st in stmts {
        match st {
            Stmt::Expr(e) | Stmt::Assign(_, e) | Stmt::PlusAssign(_, e) => check_expr_paths(e, dir, diags),
            Stmt::If(branches, else_b) => {
                for (cond, body) in branches {
                    check_expr_paths(cond, dir, diags);
                    check_stmts_paths(body, dir, diags);
                }
                check_stmts_paths(else_b, dir, diags);
            }
            Stmt::Foreach(_, iter, body) => {
                check_expr_paths(iter, dir, diags);
                check_stmts_paths(body, dir, diags);
            }
            Stmt::Break | Stmt::Continue => {}
        }
    }
}

fn check_expr_paths(e: &Expr, dir: &str, diags: &mut Vec<Json>) {
    if let ExprKind::Call(name, args) = &e.kind {
        if name == "subdir" {
            if let Some(Expr { kind: ExprKind::Str(sub), line }) = args.pos.first() {
                let sub_dir = join(dir, sub);
                if !is_file(&join(&sub_dir, "kaon.build")) && !is_file(&join(&sub_dir, "meson.build")) {
                    let l = line.saturating_sub(1);
                    diags.push(json!({
                        "range": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": 80}},
                        "severity": 2,
                        "source": "kaon-lsp",
                        "message": format!("subdir `{sub}` has no kaon.build or meson.build")
                    }));
                }
            }
        }
    }
}

fn collect_build_symbols(stmts: &[Stmt], out: &mut Vec<Json>) {
    for st in stmts {
        match st {
            Stmt::Assign(name, expr) => {
                let l = expr.line.saturating_sub(1);
                out.push(json!({
                    "name": name,
                    "kind": 13,
                    "range": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": 80}},
                    "selectionRange": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": name.len()}}
                }));
            }
            Stmt::Expr(Expr { kind: ExprKind::Call(func, args), line }) => {
                if matches!(func.as_str(), "project" | "executable" | "library" | "static_library" | "shared_library" | "both_libraries" | "custom_target" | "test" | "benchmark" | "subdir" | "option") {
                    let label = match args.pos.first() {
                        Some(Expr { kind: ExprKind::Str(s), .. }) => format!("{func}('{s}')"),
                        _ => func.clone(),
                    };
                    let l = line.saturating_sub(1);
                    out.push(json!({
                        "name": label,
                        "kind": 12,
                        "range": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": 80}},
                        "selectionRange": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": func.len()}}
                    }));
                }
            }
            Stmt::If(branches, else_b) => {
                for (_, body) in branches {
                    collect_build_symbols(body, out);
                }
                collect_build_symbols(else_b, out);
            }
            Stmt::Foreach(_, _, body) => collect_build_symbols(body, out),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Cursor & Formatting Helpers
// ---------------------------------------------------------------------------

fn word_span_at(text: &str, line: usize, ch: usize) -> Option<(String, usize, usize)> {
    let l = text.lines().nth(line)?;
    let b = l.as_bytes();
    let idx = ch.min(b.len());
    let is_w = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut start = idx;
    while start > 0 && is_w(b[start - 1]) {
        start -= 1;
    }
    let mut end = idx;
    while end < b.len() && is_w(b[end]) {
        end += 1;
    }
    if start < end {
        Some((l[start..end].to_string(), start, end))
    } else {
        None
    }
}

fn word_at(text: &str, line: usize, ch: usize) -> Option<String> {
    word_span_at(text, line, ch).map(|(w, _, _)| w)
}

fn string_at(text: &str, line: usize, ch: usize) -> Option<String> {
    let l = text.lines().nth(line)?;
    let b = l.as_bytes();
    let idx = ch.min(b.len());
    let mut start = idx;
    while start > 0 && b[start - 1] != b'\'' {
        start -= 1;
    }
    if start == 0 {
        return None;
    }
    let mut end = idx;
    while end < b.len() && b[end] != b'\'' {
        end += 1;
    }
    if end >= b.len() {
        return None;
    }
    Some(l[start..end].to_string())
}

fn enclosing_call(text: &str, line: usize, ch: usize) -> Option<(String, usize)> {
    let l = text.lines().nth(line)?;
    let prefix = &l[..ch.min(l.len())];
    let b = prefix.as_bytes();
    let mut depth = 0isize;
    let mut commas = 0usize;
    let mut open_pos = None;
    let mut i = b.len();
    while i > 0 {
        i -= 1;
        match b[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    open_pos = Some(i);
                    break;
                }
                depth -= 1;
            }
            b',' if depth == 0 => commas += 1,
            _ => {}
        }
    }
    let lp = open_pos?;
    let before = prefix[..lp].trim_end();
    let eb = before.as_bytes();
    let mut start = eb.len();
    while start > 0 && (eb[start - 1].is_ascii_alphanumeric() || eb[start - 1] == b'_') {
        start -= 1;
    }
    if start < eb.len() {
        Some((before[start..].to_string(), commas))
    } else {
        None
    }
}

fn sym_kind_to_completion_kind(k: i64) -> i64 {
    match k {
        SYM_NAMESPACE => 9,
        SYM_CLASS => 7,
        SYM_STRUCT => 22,
        SYM_ENUM => 13,
        SYM_FUNCTION => 3,
        SYM_METHOD => 2,
        _ => 21,
    }
}

fn format_cpp_hover(sym: &CppSymbol) -> String {
    let mut md = format!("```cpp\n{}\n```", sym.signature);
    if !sym.doc.is_empty() {
        md.push_str("\n\n");
        md.push_str(&sym.doc);
    }
    let file_name = sym.file.rsplit('/').next().unwrap_or(&sym.file);
    md.push_str(&format!("\n\n*`{}` — `{}:{}`*", sym.qualified, file_name, sym.line + 1));
    md
}

fn sym_to_hierarchy_item(sym: &CppSymbol) -> Json {
    json!({
        "name": sym.name,
        "detail": sym.qualified,
        "kind": sym.kind,
        "uri": path_to_uri(&sym.file),
        "range": {
            "start": {"line": sym.line, "character": 0},
            "end": {"line": sym.body_end_line.max(sym.line), "character": sym.end_col.max(1)}
        },
        "selectionRange": {
            "start": {"line": sym.line, "character": sym.col},
            "end": {"line": sym.line, "character": sym.end_col}
        }
    })
}

// ---------------------------------------------------------------------------
// Core LSP 3.18 Message Handler (Multi-Client Safe)
// ---------------------------------------------------------------------------

pub fn handle_message(
    msg: &Json,
    session: &mut ClientSession,
    hub: &Arc<RwLock<SharedHub>>,
) -> Vec<Json> {
    let method = msg["method"].as_str().unwrap_or_default();
    let id = &msg["id"];
    let mut out = Vec::new();

    // Respect `$/cancelRequest`
    if !id.is_null() {
        let id_key = id.to_string();
        if session.cancelled.remove(&id_key) {
            out.push(json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "error": {"code": -32800, "message": "Request cancelled"}
            }));
            return out;
        }
    }

    match method {
        "$/cancelRequest" => {
            if !msg["params"]["id"].is_null() {
                session.cancelled.insert(msg["params"]["id"].to_string());
            }
        }
        "$/setTrace" | "initialized" => {}
        "initialize" => {
            session.encoding = PositionEncoding::negotiate(
                msg["params"]["capabilities"]["general"]["positionEncodings"].as_array(),
            );
            // Collect workspaceFolders, rootUri, and rootPath.
            if let Some(folders) = msg["params"]["workspaceFolders"].as_array() {
                for f in folders {
                    if let Some(u) = f["uri"].as_str() {
                        let p = uri_to_path(u);
                        if !p.is_empty() && !session.roots.contains(&p) {
                            session.roots.push(p);
                        }
                    }
                }
            }
            if let Some(r) = msg["params"]["rootUri"]
                .as_str()
                .map(uri_to_path)
                .or_else(|| msg["params"]["rootPath"].as_str().map(|s| normalize(&slashes(s))))
            {
                if !r.is_empty() && !session.roots.contains(&r) {
                    session.roots.push(r);
                }
            }
            {
                let mut h = hub.write().unwrap();
                for r in &session.roots {
                    h.ensure_workspace(r);
                }
            }

            let tok_types: Vec<Json> = SEMANTIC_TOKEN_TYPES.iter().map(|&s| Json::from(s)).collect();
            let tok_mods: Vec<Json> = SEMANTIC_TOKEN_MODIFIERS.iter().map(|&s| Json::from(s)).collect();

            out.push(json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "result": {
                    "capabilities": {
                        "positionEncoding": session.encoding.as_str(),
                        "textDocumentSync": {
                            "openClose": true,
                            "change": 2,
                            "save": {"includeText": true}
                        },
                        "hoverProvider": true,
                        "completionProvider": {
                            "triggerCharacters": [".", ":", ">", "\"", "/", "(", ","]
                        },
                        "inlineCompletionProvider": true,
                        "signatureHelpProvider": {
                            "triggerCharacters": ["(", ","]
                        },
                        "declarationProvider": true,
                        "definitionProvider": true,
                        "typeDefinitionProvider": true,
                        "implementationProvider": true,
                        "referencesProvider": true,
                        "documentHighlightProvider": true,
                        "documentSymbolProvider": true,
                        "workspaceSymbolProvider": true,
                        "foldingRangeProvider": true,
                        "selectionRangeProvider": true,
                        "documentLinkProvider": {"resolveProvider": false},
                        "inlayHintProvider": true,
                        "callHierarchyProvider": true,
                        "typeHierarchyProvider": true,
                        "renameProvider": {"prepareProvider": true},
                        "codeActionProvider": {
                            "codeActionKinds": [
                                "quickfix",
                                "refactor.extract",
                                "refactor.inline",
                                "refactor.rewrite",
                                "source.organizeImports",
                                "source.formatDocument"
                            ]
                        },
                        "documentFormattingProvider": true,
                        "documentRangeFormattingProvider": true,
                        "semanticTokensProvider": {
                            "legend": {
                                "tokenTypes": tok_types,
                                "tokenModifiers": tok_mods
                            },
                            "full": true,
                            "range": true
                        },
                        "diagnosticProvider": {
                            "identifier": "kaon-lsp",
                            "interFileDependencies": true,
                            "workspaceDiagnostics": true
                        },
                        "workspace": {
                            "workspaceFolders": {
                                "supported": true,
                                "changeNotifications": true
                            }
                        }
                    },
                    "serverInfo": {
                        "name": "kaon-lsp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }));
        }
        "shutdown" => {
            session.shutdown = true;
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": Json::Null}));
        }
        "workspace/didChangeWorkspaceFolders" => {
            if let Some(added) = msg["params"]["event"]["added"].as_array() {
                let mut h = hub.write().unwrap();
                for f in added {
                    if let Some(u) = f["uri"].as_str() {
                        let p = uri_to_path(u);
                        if !p.is_empty() && !session.roots.contains(&p) {
                            session.roots.push(p.clone());
                            h.ensure_workspace(&p);
                        }
                    }
                }
            }
            if let Some(removed) = msg["params"]["event"]["removed"].as_array() {
                for f in removed {
                    if let Some(u) = f["uri"].as_str() {
                        let p = uri_to_path(u);
                        session.roots.retain(|r| r != &p);
                    }
                }
            }
        }
        "workspace/didChangeWatchedFiles" => {
            if let Some(changes) = msg["params"]["changes"].as_array() {
                let mut h = hub.write().unwrap();
                for c in changes {
                    if let Some(u) = c["uri"].as_str() {
                        let path = uri_to_path(u);
                        if is_cpp_file(&path) {
                            if let Ok(txt) = std::fs::read_to_string(&path) {
                                h.update_file(&path, &txt, &session.roots);
                            }
                        }
                    }
                }
            }
        }
        "textDocument/didOpen" => {
            if let (Some(uri), Some(text)) = (
                msg["params"]["textDocument"]["uri"].as_str(),
                msg["params"]["textDocument"]["text"].as_str(),
            ) {
                session.docs.insert(uri.to_string(), text.to_string());
                let path = uri_to_path(uri);
                let mut h = hub.write().unwrap();
                if is_cpp_file(&path) {
                    h.update_file(&path, text, &session.roots);
                }
                let (_, diags) = h.diagnostics_for(uri, text, &session.roots);
                out.push(json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {"uri": uri, "diagnostics": diags}
                }));
            }
        }
        "textDocument/didChange" => {
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                if let Some(changes) = msg["params"]["contentChanges"].as_array() {
                    let mut current = session.docs.get(uri).cloned().unwrap_or_default();
                    for ch in changes {
                        let Some(new_text) = ch["text"].as_str() else { continue };
                        if !ch["range"].is_null() {
                            let sl = ch["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
                            let sc = ch["range"]["start"]["character"].as_u64().unwrap_or(0) as usize;
                            let el = ch["range"]["end"]["line"].as_u64().unwrap_or(0) as usize;
                            let ec = ch["range"]["end"]["character"].as_u64().unwrap_or(0) as usize;
                            current = apply_incremental_change(&current, sl, sc, el, ec, new_text, session.encoding);
                        } else {
                            current = new_text.to_string();
                        }
                    }
                    session.docs.insert(uri.to_string(), current.clone());
                    let path = uri_to_path(uri);
                    let mut h = hub.write().unwrap();
                    if is_cpp_file(&path) {
                        h.update_file(&path, &current, &session.roots);
                    }
                    let (_, diags) = h.diagnostics_for(uri, &current, &session.roots);
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {"uri": uri, "diagnostics": diags}
                    }));
                }
            }
        }
        "textDocument/didSave" => {
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                if let Some(t) = msg["params"]["text"].as_str() {
                    session.docs.insert(uri.to_string(), t.to_string());
                }
                if let Some(text) = session.docs.get(uri).cloned() {
                    let path = uri_to_path(uri);
                    let mut h = hub.write().unwrap();
                    if is_cpp_file(&path) {
                        h.update_file(&path, &text, &session.roots);
                    }
                    let (_, diags) = h.diagnostics_for(uri, &text, &session.roots);
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {"uri": uri, "diagnostics": diags}
                    }));
                }
            }
        }
        "textDocument/didClose" => {
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                session.docs.remove(uri);
            }
        }
        // LSP 3.17 / 3.18 Pull Diagnostics
        "textDocument/diagnostic" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let prev_id = msg["params"]["previousResultId"].as_str();
            let text = session
                .docs
                .get(uri)
                .cloned()
                .or_else(|| std::fs::read_to_string(uri_to_path(uri)).ok())
                .unwrap_or_default();
            let mut h = hub.write().unwrap();
            let (result_id, diags) = h.diagnostics_for(uri, &text, &session.roots);
            let result = if prev_id == Some(result_id.as_str()) {
                json!({"kind": "unchanged", "resultId": result_id})
            } else {
                json!({"kind": "full", "resultId": result_id, "items": diags})
            };
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result}));
        }
        "workspace/diagnostic" => {
            let mut prev_map: HashMap<String, String> = HashMap::new();
            if let Some(arr) = msg["params"]["previousResultIds"].as_array() {
                for item in arr {
                    if let (Some(u), Some(v)) = (item["uri"].as_str(), item["value"].as_str()) {
                        prev_map.insert(u.to_string(), v.to_string());
                    }
                }
            }
            let mut items = Vec::new();
            let mut h = hub.write().unwrap();
            for (uri, text) in &session.docs {
                let (rid, diags) = h.diagnostics_for(uri, text, &session.roots);
                if prev_map.get(uri).map(String::as_str) == Some(rid.as_str()) {
                    items.push(json!({"uri": uri, "kind": "unchanged", "resultId": rid}));
                } else {
                    items.push(json!({"uri": uri, "kind": "full", "resultId": rid, "items": diags}));
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": {"items": items}}));
        }
        // Semantic Tokens (full + range)
        "textDocument/semanticTokens/full" | "textDocument/semanticTokens/range" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let (sl, el) = if method.ends_with("/range") {
                (
                    msg["params"]["range"]["start"]["line"].as_u64().unwrap_or(0) as usize,
                    msg["params"]["range"]["end"]["line"].as_u64().unwrap_or(usize::MAX as u64) as usize,
                )
            } else {
                (0, usize::MAX)
            };
            let data: Vec<Json> = if is_cpp_file(&path) {
                if let Some(text) = session.docs.get(uri) {
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    h.workspaces
                        .get(&wk)
                        .map(|ws| ws.compute_semantic_tokens(text, sl, el).into_iter().map(|n| Json::from(n as i64)).collect())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": {"data": data}}));
        }
        // Inlay Hints
        "textDocument/inlayHint" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let sl = msg["params"]["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
            let el = msg["params"]["range"]["end"]["line"].as_u64().unwrap_or(usize::MAX as u64) as usize;
            let path = uri_to_path(uri);
            let mut hints = Vec::new();
            if is_cpp_file(&path) {
                if let Some(text) = session.docs.get(uri) {
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        for item in ws.compute_inlay_hints(&path, text, sl, el) {
                            hints.push(json!({
                                "position": {"line": item.line, "character": item.col},
                                "label": item.label,
                                "kind": item.kind,
                                "paddingRight": true
                            }));
                        }
                        if h.enable_compiler_diag {
                            if let Some(sema) = crate::clang_sema::query_sema_ast(ws, &path, text) {
                                for s in sema.symbols {
                                    if s.is_auto && s.line >= sl && s.line <= el {
                                        hints.push(json!({
                                            "position": {"line": s.line, "character": s.end_col},
                                            "label": format!(": {}", s.qual_type),
                                            "kind": 1,
                                            "paddingLeft": true
                                        }));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": hints}));
        }
        // Folding Ranges
        "textDocument/foldingRange" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let folds: Vec<Json> = session
                .docs
                .get(uri)
                .map(|t| {
                    compute_folding_ranges(t)
                        .into_iter()
                        .map(|f| json!({"startLine": f.start_line, "endLine": f.end_line, "kind": f.kind}))
                        .collect()
                })
                .unwrap_or_default();
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": folds}));
        }
        // Selection Range (smart delimiter expansion)
        "textDocument/selectionRange" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let mut results = Vec::new();
            if let (Some(text), Some(positions)) = (
                session.docs.get(uri),
                msg["params"]["positions"].as_array(),
            ) {
                for pos in positions {
                    let ln = pos["line"].as_u64().unwrap_or(0) as usize;
                    let ch = pos["character"].as_u64().unwrap_or(0) as usize;
                    let spans = compute_selection_ranges(text, ln, ch);
                    let mut node = Json::Null;
                    for &(sl, sc, el, ec) in spans.iter().rev() {
                        let range = json!({
                            "start": {"line": sl, "character": sc},
                            "end": {"line": el, "character": ec}
                        });
                        node = if node.is_null() {
                            json!({"range": range})
                        } else {
                            json!({"range": range, "parent": node})
                        };
                    }
                    if !node.is_null() {
                        results.push(node);
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": results}));
        }
        // Document Links (#include & C++20/23 import module links)
        "textDocument/documentLink" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let mut links = Vec::new();
            if is_cpp_file(&path) {
                let h = hub.read().unwrap();
                let wk = h.workspace_key_for(&path, &session.roots);
                if let Some(ws) = h.workspaces.get(&wk) {
                    if let Some(fi) = ws.files.get(&path) {
                        for inc in &fi.includes {
                            if let Some(target) = &inc.resolved {
                                links.push(json!({
                                    "range": {
                                        "start": {"line": inc.line, "character": 0},
                                        "end": {"line": inc.line, "character": inc.header.len() + 12}
                                    },
                                    "target": path_to_uri(target),
                                    "tooltip": format!("Open header {}", inc.header)
                                }));
                            }
                        }
                        for imp in &fi.module_imports {
                            if let Some(target) = ws.module_map.get(&imp.module_name) {
                                links.push(json!({
                                    "range": {
                                        "start": {"line": imp.line, "character": 0},
                                        "end": {"line": imp.line, "character": imp.module_name.len() + 8}
                                    },
                                    "target": path_to_uri(target),
                                    "tooltip": format!("Open C++23 module {}", imp.module_name)
                                }));
                            }
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": links}));
        }
        // Switch Source / Header (clangd/clice compatible)
        "textDocument/switchSourceHeader" => {
            let uri = msg["params"]["uri"]
                .as_str()
                .or_else(|| msg["params"]["textDocument"]["uri"].as_str())
                .unwrap_or_default();
            let path = uri_to_path(uri);
            let h = hub.read().unwrap();
            let wk = h.workspace_key_for(&path, &session.roots);
            let target = h
                .workspaces
                .get(&wk)
                .and_then(|ws| ws.find_switch_source_header(&path))
                .map(|p| Json::from(path_to_uri(&p)))
                .unwrap_or(Json::Null);
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": target}));
        }
        // Switch Header Compilation Context (kaon/clice compatible)
        "kaon/switchContext" | "clice/switchContext" => {
            let uri = msg["params"]["uri"]
                .as_str()
                .or_else(|| msg["params"]["textDocument"]["uri"].as_str())
                .unwrap_or_default();
            let path = uri_to_path(uri);
            let target_uri = msg["params"]["context"].as_str().or_else(|| msg["params"]["contextUri"].as_str());
            let mut h = hub.write().unwrap();
            let wk = h.workspace_key_for(&path, &session.roots);
            let result = if let Some(ws) = h.workspaces.get_mut(&wk) {
                if let Some(t) = target_uri {
                    let tp = uri_to_path(t);
                    ws.switch_header_context(&path, &tp);
                }
                let contexts: Vec<Json> = ws
                    .header_contexts_for(&path)
                    .into_iter()
                    .map(|c| Json::from(path_to_uri(&c)))
                    .collect();
                let active = ws
                    .active_header_context
                    .get(&path)
                    .map(|p| Json::from(path_to_uri(p)))
                    .unwrap_or(Json::Null);
                json!({"active": active, "contexts": contexts})
            } else {
                json!({"active": Json::Null, "contexts": []})
            };
            h.diag_cache.retain(|(p, _), _| p != &path);
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result}));
        }
        // Switch Active compile_commands.json Build Config (kaon/clice compatible)
        "kaon/switchConfig" | "clice/switchConfig" => {
            let config_name = msg["params"]["config"].as_str().or_else(|| msg["params"]["name"].as_str());
            let root_hint = msg["params"]["uri"].as_str().map(uri_to_path).unwrap_or_default();
            let mut h = hub.write().unwrap();
            let wk = if !root_hint.is_empty() {
                h.workspace_key_for(&root_hint, &session.roots)
            } else {
                session.roots.first().cloned().unwrap_or_default()
            };
            let result = if let Some(ws) = h.workspaces.get_mut(&wk) {
                let switched = config_name.is_some_and(|n| ws.switch_build_config(n).is_ok());
                let configs: Vec<Json> = ws.build_configs.keys().map(|k| Json::from(k.as_str())).collect();
                let active = ws
                    .active_config
                    .as_deref()
                    .map(Json::from)
                    .unwrap_or(Json::Null);
                json!({"switched": switched, "active": active, "configs": configs})
            } else {
                json!({"switched": false, "active": Json::Null, "configs": []})
            };
            h.diag_cache.clear();
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result}));
        }
        // Document Highlight
        "textDocument/documentHighlight" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut highlights = Vec::new();
            if let Some(text) = session.docs.get(uri) {
                if let Some(w) = word_at(text, line, ch) {
                    let mut live = HashMap::new();
                    live.insert(path.clone(), text.clone());
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        for (f, ln, col, end_col) in ws.find_references(&w, &live) {
                            if f == path {
                                highlights.push(json!({
                                    "range": {
                                        "start": {"line": ln, "character": col},
                                        "end": {"line": ln, "character": end_col}
                                    },
                                    "kind": 1
                                }));
                            }
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": highlights}));
        }
        // Hover
        "textDocument/hover" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let hover_md = session.docs.get(uri).and_then(|t| {
                if is_cpp_file(&path) {
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    let ws = h.workspaces.get(&wk)?;
                    if let Some(w) = word_at(t, line, ch) {
                        let mut md = ws.find_definitions(&w, &path).first().map(|sym| format_cpp_hover(sym));
                        if h.enable_compiler_diag {
                            if let Some(macros) = crate::clang_sema::query_macros_and_branches(ws, &path, t) {
                                if let Some(def_line) = macros.defines.get(&w) {
                                    let macro_md = format!("```cpp\n{def_line}\n```\n\n*(Macro expansion from Clang)*");
                                    md = Some(match md {
                                        Some(existing) => format!("{existing}\n\n{macro_md}"),
                                        None => macro_md,
                                    });
                                }
                            }
                            if let Some(sema) = crate::clang_sema::query_sema_ast(ws, &path, t) {
                                if let Some(ss) = sema.find_at(line, ch, &w) {
                                    let sema_md = crate::clang_sema::SemaInfo::format_hover(ss);
                                    md = Some(match md {
                                        Some(existing) => format!("{existing}\n\n{sema_md}"),
                                        None => sema_md,
                                    });
                                }
                            }
                        }
                        if md.is_some() {
                            return md;
                        }
                    }
                    if let Some(fi) = ws.files.get(&path) {
                        if let Some(inc) = fi.includes.iter().find(|i| i.line == line) {
                            let target = inc.resolved.as_deref().unwrap_or("(system / unresolved)");
                            let flags = ws
                                .compile_cmd_for(&path)
                                .map(|c| {
                                    let defs = if c.defines.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" | `-D`: `{}`", c.defines.join(", "))
                                    };
                                    format!(
                                        "\n\n**Compiler:** `{}` `{}` ({} `-I` dirs{})",
                                        c.compiler,
                                        c.std_flag.as_deref().unwrap_or(""),
                                        c.include_dirs.len(),
                                        defs
                                    )
                                })
                                .unwrap_or_default();
                            let kind = if inc.is_system { "system" } else { "local" };
                            return Some(format!("`#include` ({kind}) `{}` → `{target}`{flags}", inc.header));
                        }
                    }
                    None
                } else {
                    let w = word_at(t, line, ch)?;
                    BUILTIN_DOCS.iter().find(|(k, _)| *k == w).map(|(_, d)| (*d).to_string())
                }
            });
            let result = match hover_md {
                Some(md) => json!({"contents": {"kind": "markdown", "value": md}}),
                None => Json::Null,
            };
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result}));
        }
        // Completion
        "textDocument/completion" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut items = Vec::new();
            if is_cpp_file(&path) {
                let prefix = session
                    .docs
                    .get(uri)
                    .and_then(|t| word_at(t, line, ch))
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let h = hub.read().unwrap();
                let wk = h.workspace_key_for(&path, &session.roots);
                let mut seen = HashSet::new();
                if let Some(ws) = h.workspaces.get(&wk) {
                    for sym in ws.search_symbols(&prefix, 80) {
                        if seen.insert(sym.name.clone()) {
                            items.push(json!({
                                "label": sym.name,
                                "kind": sym_kind_to_completion_kind(sym.kind),
                                "detail": sym.signature,
                                "documentation": sym.doc
                            }));
                        }
                    }
                }
                for &kw in CPP_KEYWORDS {
                    if prefix.is_empty() || kw.starts_with(&prefix) {
                        items.push(json!({"label": kw, "kind": 14}));
                    }
                }
            } else {
                for &(name, doc) in BUILTIN_DOCS {
                    items.push(json!({"label": name, "kind": 3, "documentation": doc}));
                }
                for &kw in COMMON_KWARGS {
                    items.push(json!({"label": format!("{kw}: "), "kind": 5}));
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": items}));
        }
        // LSP 3.18 Inline Completion
        "textDocument/inlineCompletion" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut items = Vec::new();
            if is_cpp_file(&path) {
                if let Some(text) = session.docs.get(uri) {
                    if let Some((prefix, start_col, _)) = word_span_at(text, line, ch) {
                        if prefix.len() >= 2 {
                            let h = hub.read().unwrap();
                            let wk = h.workspace_key_for(&path, &session.roots);
                            if let Some(ws) = h.workspaces.get(&wk) {
                                if let Some(sym) = ws
                                    .search_symbols(&prefix, 10)
                                    .into_iter()
                                    .find(|s| s.name.starts_with(&prefix) && s.name != prefix)
                                {
                                    let insert = if matches!(sym.kind, SYM_FUNCTION | SYM_METHOD) {
                                        format!("{}({})", sym.name, sym.params.join(", "))
                                    } else {
                                        sym.name.clone()
                                    };
                                    items.push(json!({
                                        "insertText": insert,
                                        "range": {
                                            "start": {"line": line, "character": start_col},
                                            "end": {"line": line, "character": ch}
                                        }
                                    }));
                                }
                            }
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": {"items": items}}));
        }
        // Signature Help
        "textDocument/signatureHelp" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let result = if is_cpp_file(&path) {
                session.docs.get(uri).and_then(|t| {
                    let (fname, param_idx) = enclosing_call(t, line, ch)?;
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    let ws = h.workspaces.get(&wk)?;
                    let defs = ws.find_definitions(&fname, &path);
                    if defs.is_empty() {
                        return None;
                    }
                    let sigs: Vec<Json> = defs
                        .iter()
                        .take(5)
                        .map(|s| {
                            let params: Vec<Json> = s.params.iter().map(|p| json!({"label": p})).collect();
                            json!({"label": s.signature, "documentation": s.doc, "parameters": params})
                        })
                        .collect();
                    Some(json!({"signatures": sigs, "activeSignature": 0, "activeParameter": param_idx}))
                })
            } else {
                None
            };
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result.unwrap_or(Json::Null)}));
        }
        // Document & Workspace Symbols
        "textDocument/documentSymbol" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let mut syms = Vec::new();
            if is_cpp_file(&path) {
                let h = hub.read().unwrap();
                let wk = h.workspace_key_for(&path, &session.roots);
                if let Some(fi) = h.workspaces.get(&wk).and_then(|ws| ws.files.get(&path)) {
                    for s in &fi.symbols {
                        syms.push(json!({
                            "name": s.name,
                            "detail": s.signature,
                            "kind": s.kind,
                            "range": {"start": {"line": s.line, "character": 0}, "end": {"line": s.body_end_line.max(s.line), "character": s.end_col.max(s.col + 1)}},
                            "selectionRange": {"start": {"line": s.line, "character": s.col}, "end": {"line": s.line, "character": s.end_col}}
                        }));
                    }
                }
            } else if let Some(text) = session.docs.get(uri) {
                if let Ok(stmts) = parse::parse(text) {
                    collect_build_symbols(&stmts, &mut syms);
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": syms}));
        }
        "workspace/symbol" => {
            let query = msg["params"]["query"].as_str().unwrap_or_default();
            let h = hub.read().unwrap();
            let mut syms = Vec::new();
            for ws in h.workspaces.values() {
                for s in ws.search_symbols(query, 100) {
                    syms.push(json!({
                        "name": s.qualified,
                        "kind": s.kind,
                        "location": {
                            "uri": path_to_uri(&s.file),
                            "range": {
                                "start": {"line": s.line, "character": s.col},
                                "end": {"line": s.line, "character": s.end_col}
                            }
                        }
                    }));
                    if syms.len() >= 100 {
                        break;
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": syms}));
        }
        // Definition / Declaration / TypeDefinition / Implementation
        "textDocument/definition"
        | "textDocument/declaration"
        | "textDocument/typeDefinition"
        | "textDocument/implementation" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let loc = if is_cpp_file(&path) {
                let h = hub.read().unwrap();
                let wk = h.workspace_key_for(&path, &session.roots);
                h.workspaces.get(&wk).and_then(|ws| {
                    if method == "textDocument/definition" {
                        if let Some(fi) = ws.files.get(&path) {
                            if let Some(target) = fi
                                .includes
                                .iter()
                                .find(|inc| inc.line == line)
                                .and_then(|inc| inc.resolved.as_ref())
                            {
                                return Some(json!({
                                    "uri": path_to_uri(target),
                                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
                                }));
                            }
                            if let Some(target) = fi
                                .module_imports
                                .iter()
                                .find(|imp| imp.line == line)
                                .and_then(|imp| ws.module_map.get(&imp.module_name))
                            {
                                return Some(json!({
                                    "uri": path_to_uri(target),
                                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
                                }));
                            }
                        }
                    }
                    let text = session.docs.get(uri)?;
                    let w = word_at(text, line, ch)?;
                    let candidates = if method == "textDocument/declaration" {
                        ws.find_declarations(&w, &path)
                    } else if method == "textDocument/implementation" {
                        let subs = ws.find_subtypes(&w);
                        if !subs.is_empty() { subs } else { ws.find_definitions(&w, &path) }
                    } else if method == "textDocument/typeDefinition" && h.enable_compiler_diag {
                        if let Some(sema) = crate::clang_sema::query_sema_ast(ws, &path, text) {
                            if let Some(type_name) = sema
                                .find_at(line, ch, &w)
                                .and_then(|s| crate::clang_sema::SemaInfo::extract_type_ident(&s.qual_type))
                            {
                                let defs = ws.find_definitions(&type_name, &path);
                                if !defs.is_empty() { defs } else { ws.find_definitions(&w, &path) }
                            } else {
                                ws.find_definitions(&w, &path)
                            }
                        } else {
                            ws.find_definitions(&w, &path)
                        }
                    } else {
                        ws.find_definitions(&w, &path)
                    };
                    let sym = candidates.first()?;
                    Some(json!({
                        "uri": path_to_uri(&sym.file),
                        "range": {
                            "start": {"line": sym.line, "character": sym.col},
                            "end": {"line": sym.line, "character": sym.end_col}
                        }
                    }))
                })
            } else {
                session.docs.get(uri).and_then(|t| {
                    let s = string_at(t, line, ch)?;
                    let doc_dir = dirname(&path);
                    let direct = join(doc_dir, &s);
                    let target = if is_file(&direct) {
                        direct
                    } else if is_file(&join(&direct, "kaon.build")) {
                        join(&direct, "kaon.build")
                    } else if is_file(&join(&direct, "meson.build")) {
                        join(&direct, "meson.build")
                    } else {
                        return None;
                    };
                    Some(json!({
                        "uri": path_to_uri(&target),
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
                    }))
                })
            };
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": loc.unwrap_or(Json::Null)}));
        }
        // References
        "textDocument/references" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut locs = Vec::new();
            if is_cpp_file(&path) {
                if let Some(w) = session.docs.get(uri).and_then(|t| word_at(t, line, ch)) {
                    let live: HashMap<String, String> = session
                        .docs
                        .iter()
                        .map(|(u, txt)| (uri_to_path(u), txt.clone()))
                        .collect();
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        for (f, ln, col, end_col) in ws.find_references(&w, &live) {
                            locs.push(json!({
                                "uri": path_to_uri(&f),
                                "range": {
                                    "start": {"line": ln, "character": col},
                                    "end": {"line": ln, "character": end_col}
                                }
                            }));
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": locs}));
        }
        // PrepareRename + Rename (Cross-File WorkspaceEdit)
        "textDocument/prepareRename" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let result = session.docs.get(uri).and_then(|t| {
                let (w, sc, ec) = word_span_at(t, line, ch)?;
                if CPP_KEYWORDS.contains(&w.as_str()) {
                    return None;
                }
                Some(json!({
                    "range": {"start": {"line": line, "character": sc}, "end": {"line": line, "character": ec}},
                    "placeholder": w
                }))
            });
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result.unwrap_or(Json::Null)}));
        }
        "textDocument/rename" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let new_name = msg["params"]["newName"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let mut changes_map = json::Map::new();
            if is_cpp_file(&path) && !new_name.is_empty() {
                if let Some(w) = session.docs.get(uri).and_then(|t| word_at(t, line, ch)) {
                    let live: HashMap<String, String> = session
                        .docs
                        .iter()
                        .map(|(u, txt)| (uri_to_path(u), txt.clone()))
                        .collect();
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        let mut by_uri: HashMap<String, Vec<Json>> = HashMap::new();
                        for (f, ln, col, end_col) in ws.find_references(&w, &live) {
                            by_uri.entry(path_to_uri(&f)).or_default().push(json!({
                                "range": {"start": {"line": ln, "character": col}, "end": {"line": ln, "character": end_col}},
                                "newText": new_name
                            }));
                        }
                        for (u, edits) in by_uri {
                            changes_map.insert(u, Json::Array(edits));
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": {"changes": Json::Object(changes_map)}}));
        }
        // Call Hierarchy
        "textDocument/prepareCallHierarchy" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut items = Vec::new();
            if is_cpp_file(&path) {
                if let Some(w) = session.docs.get(uri).and_then(|t| word_at(t, line, ch)) {
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        if let Some(sym) = ws
                            .find_definitions(&w, &path)
                            .into_iter()
                            .find(|s| matches!(s.kind, SYM_FUNCTION | SYM_METHOD))
                        {
                            items.push(sym_to_hierarchy_item(sym));
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": items}));
        }
        "callHierarchy/incomingCalls" => {
            let name = msg["params"]["item"]["name"].as_str().unwrap_or_default();
            let uri = msg["params"]["item"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let live: HashMap<String, String> = session.docs.iter().map(|(u, t)| (uri_to_path(u), t.clone())).collect();
            let h = hub.read().unwrap();
            let wk = h.workspace_key_for(&path, &session.roots);
            let calls: Vec<Json> = h
                .workspaces
                .get(&wk)
                .map(|ws| {
                    ws.find_incoming_calls(name, &live)
                        .into_iter()
                        .map(|(caller, ln, col, end_col)| {
                            json!({
                                "from": sym_to_hierarchy_item(caller),
                                "fromRanges": [{"start": {"line": ln, "character": col}, "end": {"line": ln, "character": end_col}}]
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": calls}));
        }
        "callHierarchy/outgoingCalls" => {
            let name = msg["params"]["item"]["name"].as_str().unwrap_or_default();
            let uri = msg["params"]["item"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let live: HashMap<String, String> = session.docs.iter().map(|(u, t)| (uri_to_path(u), t.clone())).collect();
            let h = hub.read().unwrap();
            let wk = h.workspace_key_for(&path, &session.roots);
            let calls: Vec<Json> = h
                .workspaces
                .get(&wk)
                .and_then(|ws| {
                    let caller = ws.find_definitions(name, &path).into_iter().next()?;
                    Some(
                        ws.find_outgoing_calls(caller, &live)
                            .into_iter()
                            .map(|(callee, ln, col, end_col)| {
                                json!({
                                    "to": sym_to_hierarchy_item(callee),
                                    "fromRanges": [{"start": {"line": ln, "character": col}, "end": {"line": ln, "character": end_col}}]
                                })
                            })
                            .collect(),
                    )
                })
                .unwrap_or_default();
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": calls}));
        }
        // Type Hierarchy
        "textDocument/prepareTypeHierarchy" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut items = Vec::new();
            if is_cpp_file(&path) {
                if let Some(w) = session.docs.get(uri).and_then(|t| word_at(t, line, ch)) {
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        if let Some(sym) = ws
                            .find_definitions(&w, &path)
                            .into_iter()
                            .find(|s| matches!(s.kind, SYM_CLASS | SYM_STRUCT))
                        {
                            items.push(sym_to_hierarchy_item(sym));
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": items}));
        }
        "typeHierarchy/supertypes" | "typeHierarchy/subtypes" => {
            let name = msg["params"]["item"]["name"].as_str().unwrap_or_default();
            let uri = msg["params"]["item"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let h = hub.read().unwrap();
            let wk = h.workspace_key_for(&path, &session.roots);
            let items: Vec<Json> = h
                .workspaces
                .get(&wk)
                .map(|ws| {
                    let syms = if method.ends_with("supertypes") {
                        ws.find_supertypes(name)
                    } else {
                        ws.find_subtypes(name)
                    };
                    syms.into_iter().map(sym_to_hierarchy_item).collect()
                })
                .unwrap_or_default();
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": items}));
        }
        // Code Actions (Sort #includes + Format Document)
        "textDocument/codeAction" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let mut actions = Vec::new();
            if let Some(t) = session.docs.get(uri) {
                let line_count = t.lines().count() + 1;
                if is_cpp_file(&path) {
                    let sorted = format_cpp(t, CppStyle::Google, true);
                    if sorted != *t {
                        let mut ch = json::Map::new();
                        ch.insert(
                            uri.to_string(),
                            json!([{"range": {"start": {"line": 0, "character": 0}, "end": {"line": line_count, "character": 0}}, "newText": sorted}]),
                        );
                        actions.push(json!({
                            "title": "Kaon: Sort #include directives & format",
                            "kind": "source.organizeImports",
                            "edit": {"changes": Json::Object(ch)}
                        }));
                    }
                    let h = hub.read().unwrap();
                    let wk = h.workspace_key_for(&path, &session.roots);
                    if let Some(ws) = h.workspaces.get(&wk) {
                        let sl = msg["params"]["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
                        let sc = msg["params"]["range"]["start"]["character"].as_u64().unwrap_or(0) as usize;
                        let el = msg["params"]["range"]["end"]["line"].as_u64().unwrap_or(sl as u64) as usize;
                        let ec = msg["params"]["range"]["end"]["character"].as_u64().unwrap_or(sc as u64) as usize;
                        for act in crate::refactor::collect_refactor_actions(ws, &path, t, sl, sc, el, ec, h.enable_compiler_diag) {
                            let mut by_uri: HashMap<String, Vec<Json>> = HashMap::new();
                            for e in act.edits {
                                let u = if e.file == path { uri.to_string() } else { path_to_uri(&e.file) };
                                by_uri.entry(u).or_default().push(json!({
                                    "range": {
                                        "start": {"line": e.start_line, "character": e.start_col},
                                        "end": {"line": e.end_line, "character": e.end_col}
                                    },
                                    "newText": e.new_text
                                }));
                            }
                            let mut ch = json::Map::new();
                            for (u, edits) in by_uri {
                                ch.insert(u, Json::Array(edits));
                            }
                            actions.push(json!({
                                "title": act.title,
                                "kind": act.kind,
                                "edit": {"changes": Json::Object(ch)}
                            }));
                        }
                        // One-click C++23 STL auto-include quick-fixes from live diagnostics
                        let mut diag_msgs: Vec<String> = Vec::new();
                        if let Some(ctx_diags) = msg["params"]["context"]["diagnostics"].as_array() {
                            for d in ctx_diags {
                                if let Some(m) = d["message"].as_str() {
                                    diag_msgs.push(m.to_string());
                                }
                            }
                        }
                        if diag_msgs.is_empty() {
                            let h_val = fnv1a_64(t.as_bytes());
                            if let Some((_, cached)) = h.diag_cache.get(&(path.clone(), h_val)) {
                                for d in cached {
                                    if let Some(m) = d["message"].as_str() {
                                        diag_msgs.push(m.to_string());
                                    }
                                }
                            }
                        }
                        for act in crate::refactor::auto_include_for_diagnostics(&path, t, &diag_msgs) {
                            let mut ch = json::Map::new();
                            let edits: Vec<Json> = act
                                .edits
                                .iter()
                                .map(|e| {
                                    json!({
                                        "range": {
                                            "start": {"line": e.start_line, "character": e.start_col},
                                            "end": {"line": e.end_line, "character": e.end_col}
                                        },
                                        "newText": e.new_text
                                    })
                                })
                                .collect();
                            ch.insert(uri.to_string(), Json::Array(edits));
                            actions.push(json!({
                                "title": act.title,
                                "kind": act.kind,
                                "edit": {"changes": Json::Object(ch)}
                            }));
                        }
                    }
                    if h.enable_compiler_diag {
                        let wk = h.workspace_key_for(&path, &session.roots);
                        if let Some(ws) = h.workspaces.get(&wk) {
                            if let Some(report) = crate::clang_sema::run_clang_tidy(ws, &path, None) {
                                for fix in report.fixes.into_iter().take(12) {
                                    let (sl, sc) = crate::clang_sema::byte_offset_to_line_col(t, fix.offset);
                                    let (el, ec) = crate::clang_sema::byte_offset_to_line_col(t, fix.offset + fix.length);
                                    let mut ch = json::Map::new();
                                    ch.insert(
                                        uri.to_string(),
                                        json!([{
                                            "range": {
                                                "start": {"line": sl, "character": sc},
                                                "end": {"line": el, "character": ec}
                                            },
                                            "newText": fix.replacement
                                        }]),
                                    );
                                    actions.push(json!({
                                        "title": format!("clang-tidy [{}]: {}", fix.check_name, fix.message),
                                        "kind": "quickfix",
                                        "edit": {"changes": Json::Object(ch)}
                                    }));
                                }
                            }
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": actions}));
        }
        // Formatting (full + range)
        "textDocument/formatting" | "textDocument/rangeFormatting" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let edits = session.docs.get(uri).and_then(|t| {
                let formatted = if is_cpp_file(&path) {
                    format_cpp(t, CppStyle::Google, false)
                } else {
                    format_source(t).ok()?
                };
                if formatted == *t {
                    return Some(Vec::new());
                }
                let line_count = t.lines().count() + 1;
                Some(vec![json!({
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": line_count, "character": 0}
                    },
                    "newText": formatted
                })])
            });
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": edits.unwrap_or_default()}));
        }
        _ => {
            if !id.is_null() {
                out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": Json::Null}));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Transport Loops: Stdio, Multi-Client TCP Daemon, & Auto-Attach Proxy
// ---------------------------------------------------------------------------

fn serve_stream<R: BufRead, W: Write>(reader: &mut R, writer: &mut W, hub: &Arc<RwLock<SharedHub>>) -> u8 {
    hub.read().unwrap().active_clients.fetch_add(1, Ordering::Relaxed);
    let mut session = ClientSession::default();
    let mut exit_code = 0u8;

    while let Some(raw) = read_lsp_message(reader) {
        let Ok(msg) = json::from_str::<Json>(&raw) else { continue };
        if msg["method"].as_str() == Some("exit") {
            exit_code = u8::from(!session.shutdown);
            break;
        }
        for resp in handle_message(&msg, &mut session, hub) {
            write_lsp_message(writer, &resp);
        }
    }

    hub.read().unwrap().active_clients.fetch_sub(1, Ordering::Relaxed);
    exit_code
}

/// Runs ONE resident Kaon LSP process accepting ANY number of concurrent TCP clients.
pub fn run_lsp_tcp_server(bind_addr: &str) -> Result<u8, String> {
    let listener = TcpListener::bind(bind_addr)
        .map_err(|e| format!("kaon lsp: cannot bind `{bind_addr}`: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("kaon lsp: local_addr failed: {e}"))?;
    eprintln!("KAON_LSP_LISTEN={local_addr}");

    let hub = Arc::new(RwLock::new(SharedHub::default()));
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else { continue };
        let hub_clone = Arc::clone(&hub);
        std::thread::spawn(move || {
            let Ok(read_stream) = stream.try_clone() else { return };
            let mut reader = BufReader::new(read_stream);
            let mut writer = stream;
            let _ = serve_stream(&mut reader, &mut writer, &hub_clone);
        });
    }
    Ok(0)
}

/// Bidirectional stdio <-> TCP proxy attaching a stdio editor to a running multi-client daemon.
pub fn run_lsp_proxy(addr: &str) -> Result<u8, String> {
    let stream = TcpStream::connect(addr)
        .map_err(|e| format!("kaon lsp: cannot connect to `{addr}`: {e}"))?;
    let mut read_tcp = stream.try_clone().map_err(|e| format!("tcp clone: {e}"))?;
    let mut write_tcp = stream;

    let t = std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        let mut buf = [0u8; 8192];
        while let Ok(n) = read_tcp.read(&mut buf) {
            if n == 0 {
                break;
            }
            if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                break;
            }
        }
    });

    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 8192];
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 {
            break;
        }
        if write_tcp.write_all(&buf[..n]).is_err() || write_tcp.flush().is_err() {
            break;
        }
    }
    let _ = write_tcp.shutdown(std::net::Shutdown::Write);
    let _ = t.join();
    Ok(0)
}

fn daemon_port_file() -> String {
    let base = if cfg!(windows) {
        std::env::var("LOCALAPPDATA")
            .ok()
            .map(|p| format!("{}/kaon", slashes(&p)))
            .unwrap_or_else(|| "C:/Temp/kaon".into())
    } else {
        std::env::var("XDG_RUNTIME_DIR")
            .or_else(|_| std::env::var("XDG_CACHE_HOME"))
            .unwrap_or_else(|_| "/tmp".into())
            + "/kaon"
    };
    let _ = mkdir(&base);
    format!("{base}/lsp-daemon.addr")
}

/// Auto-attaches stdio to the local shared Kaon LSP daemon (spawning it if not already running).
pub fn run_lsp_daemon(explicit_port: Option<u16>) -> Result<u8, String> {
    let port_file = daemon_port_file();
    let target_addr = if let Some(p) = explicit_port {
        format!("127.0.0.1:{p}")
    } else if let Ok(saved) = std::fs::read_to_string(&port_file) {
        let a = saved.trim().to_string();
        if !a.is_empty() && TcpStream::connect(&a).is_ok() {
            return run_lsp_proxy(&a);
        }
        "127.0.0.1:47391".to_string()
    } else {
        "127.0.0.1:47391".to_string()
    };

    if TcpStream::connect(&target_addr).is_ok() {
        return run_lsp_proxy(&target_addr);
    }

    // Spawn a single background Kaon LSP daemon listening on `target_addr`.
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let _child = Command::new(exe)
        .args(["lsp", "--listen", &target_addr])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn kaon lsp daemon: {e}"))?;

    let _ = std::fs::write(&port_file, &target_addr);
    for _ in 0..40 {
        if TcpStream::connect(&target_addr).is_ok() {
            return run_lsp_proxy(&target_addr);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("kaon lsp daemon did not start on {target_addr}"))
}

/// Entrypoint for `kaon lsp [--listen ADDR | --connect ADDR | --daemon [--port PORT]]`.
pub fn run_lsp_cmd(args: &[String]) -> Result<u8, String> {
    let mut listen: Option<String> = None;
    let mut connect: Option<String> = None;
    let mut daemon = false;
    let mut port: Option<u16> = None;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--listen" {
            i += 1;
            listen = Some(args.get(i).ok_or("lsp: --listen needs host:port")?.clone());
        } else if let Some(v) = a.strip_prefix("--listen=") {
            listen = Some(v.to_string());
        } else if a == "--connect" {
            i += 1;
            connect = Some(args.get(i).ok_or("lsp: --connect needs host:port")?.clone());
        } else if let Some(v) = a.strip_prefix("--connect=") {
            connect = Some(v.to_string());
        } else if a == "--daemon" {
            daemon = true;
        } else if a == "--port" {
            i += 1;
            let p: u16 = args
                .get(i)
                .ok_or("lsp: --port needs a number")?
                .parse()
                .map_err(|_| "lsp: invalid --port")?;
            port = Some(p);
        } else if a == "--stdio" {
            // default mode
        } else {
            return Err(format!("lsp: unknown option `{a}`"));
        }
        i += 1;
    }

    if let Some(addr) = listen {
        return run_lsp_tcp_server(&addr);
    }
    if let Some(addr) = connect {
        return run_lsp_proxy(&addr);
    }
    if daemon {
        return run_lsp_daemon(port);
    }

    // Default: single-client stdio
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let hub = Arc::new(RwLock::new(SharedHub::default()));
    Ok(serve_stream(&mut reader, &mut writer, &hub))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_test_hub() -> Arc<RwLock<SharedHub>> {
        let mut h = SharedHub::default();
        h.enable_compiler_diag = false;
        Arc::new(RwLock::new(h))
    }

    #[test]
    fn lsp_3_18_capabilities_incremental_sync_pull_diag_and_multi_client() {
        let hub = new_test_hub();
        let mut c1 = ClientSession::default();
        let mut c2 = ClientSession::default();

        // Client 1 negotiates UTF-8 (LSP 3.18)
        let init1 = handle_message(
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"capabilities": {"general": {"positionEncodings": ["utf-8", "utf-16"]}}}
            }),
            &mut c1,
            &hub,
        );
        assert_eq!(init1[0]["result"]["capabilities"]["positionEncoding"].as_str(), Some("utf-8"));
        assert_eq!(init1[0]["result"]["capabilities"]["textDocumentSync"]["change"].as_u64(), Some(2));
        assert_eq!(init1[0]["result"]["capabilities"]["inlineCompletionProvider"].as_bool(), Some(true));
        assert_eq!(init1[0]["result"]["capabilities"]["callHierarchyProvider"].as_bool(), Some(true));
        assert_eq!(init1[0]["result"]["capabilities"]["typeHierarchyProvider"].as_bool(), Some(true));

        // Client 1 opens math.hpp + applies an incremental edit
        let h_uri = "file:///proj/math.hpp";
        let c_uri = "file:///proj/main.cpp";
        handle_message(
            &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": h_uri, "text": "class Base {};\nclass Derived : public Base {};\nint mul(int lhs, int rhs) {\n  return lhs * rhs;\n}\n"}}}),
            &mut c1,
            &hub,
        );
        // Incremental edit: add doc comment at line 0 col 0
        handle_message(
            &json!({
                "jsonrpc": "2.0", "method": "textDocument/didChange",
                "params": {
                    "textDocument": {"uri": h_uri},
                    "contentChanges": [{"range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 0}}, "text": "/// Multiplies.\n"}]
                }
            }),
            &mut c1,
            &hub,
        );
        assert!(c1.docs[h_uri].contains("/// Multiplies.\nint mul"));

        // Client 2 (different session sharing the SAME SharedHub!) opens main.cpp and queries symbols from Client 1!
        handle_message(
            &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": c_uri, "text": "#include \"math.hpp\"\nint main() {\n  return mul(3, 4);\n}\n"}}}),
            &mut c2,
            &hub,
        );

        // Cross-client Go-to-Definition
        let def = handle_message(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/definition", "params": {"textDocument": {"uri": c_uri}, "position": {"line": 2, "character": 10}}}),
            &mut c2,
            &hub,
        );
        assert!(def[0]["result"]["uri"].as_str().unwrap().ends_with("math.hpp"));

        // Pull Diagnostics with resultId -> second pull returns "unchanged"
        let pd1 = handle_message(
            &json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/diagnostic", "params": {"textDocument": {"uri": c_uri}}}),
            &mut c2,
            &hub,
        );
        assert_eq!(pd1[0]["result"]["kind"].as_str(), Some("full"));
        let rid = pd1[0]["result"]["resultId"].as_str().unwrap().to_string();
        let pd2 = handle_message(
            &json!({"jsonrpc": "2.0", "id": 4, "method": "textDocument/diagnostic", "params": {"textDocument": {"uri": c_uri}, "previousResultId": rid}}),
            &mut c2,
            &hub,
        );
        assert_eq!(pd2[0]["result"]["kind"].as_str(), Some("unchanged"));

        // Inlay Hints on `mul(3, 4)`
        let ih = handle_message(
            &json!({"jsonrpc": "2.0", "id": 5, "method": "textDocument/inlayHint", "params": {"textDocument": {"uri": c_uri}, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 5, "character": 0}}}}),
            &mut c2,
            &hub,
        );
        let hints = ih[0]["result"].as_array().unwrap();
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0]["label"].as_str(), Some("lhs:"));
        assert_eq!(hints[1]["label"].as_str(), Some("rhs:"));

        // Semantic Tokens
        let st = handle_message(
            &json!({"jsonrpc": "2.0", "id": 6, "method": "textDocument/semanticTokens/full", "params": {"textDocument": {"uri": c_uri}}}),
            &mut c2,
            &hub,
        );
        assert!(!st[0]["result"]["data"].as_array().unwrap().is_empty());

        // Type Hierarchy: Derived -> Base
        let th = handle_message(
            &json!({"jsonrpc": "2.0", "id": 7, "method": "textDocument/prepareTypeHierarchy", "params": {"textDocument": {"uri": h_uri}, "position": {"line": 1, "character": 8}}}),
            &mut c1,
            &hub,
        );
        let derived_item = th[0]["result"][0].clone();
        let supers = handle_message(
            &json!({"jsonrpc": "2.0", "id": 8, "method": "typeHierarchy/supertypes", "params": {"item": derived_item}}),
            &mut c1,
            &hub,
        );
        assert_eq!(supers[0]["result"][0]["name"].as_str(), Some("Base"));

        // Cross-file Rename
        let ren = handle_message(
            &json!({"jsonrpc": "2.0", "id": 9, "method": "textDocument/rename", "params": {"textDocument": {"uri": c_uri}, "position": {"line": 2, "character": 10}, "newName": "multiply"}}),
            &mut c2,
            &hub,
        );
        assert!(!ren[0]["result"]["changes"].as_object().unwrap().is_empty());
    }

    #[test]
    fn parses_clang_syntax_only_diagnostics() {
        let stderr = "<stdin>:4:12: error: use of undeclared identifier 'foo'\n<stdin>:7:5: warning: unused variable 'x'\n";
        let diags = parse_compiler_diagnostics(stderr);
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0]["severity"].as_u64(), Some(1));
        assert_eq!(diags[0]["range"]["start"]["line"].as_u64(), Some(3));
    }

    #[test]
    fn lsp_document_link_selection_range_and_switch_header() {
        let hub = new_test_hub();
        let mut c1 = ClientSession::default();
        let init = handle_message(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}), &mut c1, &hub);
        assert_eq!(init[0]["result"]["capabilities"]["selectionRangeProvider"].as_bool(), Some(true));
        assert!(!init[0]["result"]["capabilities"]["documentLinkProvider"].is_null());

        let m_uri = "file:///proj/math.cppm";
        let u_uri = "file:///proj/use.cpp";
        handle_message(
            &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": m_uri, "text": "export module math;\nexport int add(int a, int b) { return a + b; }\n"}}}),
            &mut c1,
            &hub,
        );
        handle_message(
            &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": u_uri, "text": "import math;\nint main() { return add(1, 2); }\n"}}}),
            &mut c1,
            &hub,
        );
        // DocumentLink resolves `import math;` -> math.cppm
        let links = handle_message(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentLink", "params": {"textDocument": {"uri": u_uri}}}),
            &mut c1,
            &hub,
        );
        let arr = links[0]["result"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0]["target"].as_str().unwrap().ends_with("math.cppm"));

        // SelectionRange returns nested ranges
        let sel = handle_message(
            &json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/selectionRange", "params": {"textDocument": {"uri": u_uri}, "positions": [{"line": 1, "character": 21}]}}),
            &mut c1,
            &hub,
        );
        assert!(!sel[0]["result"][0]["parent"].is_null());
    }
}
