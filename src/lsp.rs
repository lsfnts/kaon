//! Zero-dependency Polyglot Language Server Protocol (LSP) for BOTH:
//! - C / C++ / ObjC / Headers (`.c`, `.cc`, `.cpp`, `.h`, `.hpp`, `.ixx`, `.cppm`, etc.) —
//!   replacing external language servers (`clice` / `clangd`) with:
//!   - Live real compiler diagnostics via `clang++`/`clang -fsyntax-only` buffer piping using
//!     `compile_commands.json` flags
//!   - Parallel workspace symbol, `#include`, and cross-file reference indexing (`src/cpp_index.rs`)
//!   - Go-to-Definition (symbols & `#include` headers), Find-All-References, Workspace Symbols,
//!     Document Symbols, Rich Hover (signature + docs + compile flags), Context-Aware Completion,
//!     Signature Help, and In-Process Formatting (`src/fmt.rs`)
//! - Kaon / Meson build files (`kaon.build`, `meson.build`, `kaon.options`, `meson.options`)

use crate::cpp_index::{CppSymbol, CppWorkspaceIndex, SYM_CLASS, SYM_ENUM, SYM_FUNCTION, SYM_METHOD, SYM_NAMESPACE, SYM_STRUCT};
use crate::fmt::{CppStyle, format_cpp, format_source, is_cpp_file};
use crate::json;
use crate::json::Value as Json;
use crate::parse::{self, Expr, ExprKind, Stmt};
use crate::util::{dirname, is_file, join, normalize, slashes, which};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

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
    "alignas", "alignof", "auto", "bool", "break", "case", "catch", "char", "class", "co_await",
    "co_return", "co_yield", "concept", "const", "consteval", "constexpr", "constinit", "continue",
    "decltype", "default", "delete", "do", "double", "else", "enum", "explicit", "export", "extern",
    "false", "final", "float", "for", "friend", "if", "import", "inline", "int", "long", "module",
    "mutable", "namespace", "new", "noexcept", "nullptr", "operator", "override", "private",
    "protected", "public", "requires", "return", "short", "signed", "sizeof", "static",
    "static_assert", "static_cast", "struct", "switch", "template", "this", "thread_local",
    "throw", "true", "try", "typedef", "typename", "union", "unsigned", "using", "virtual", "void",
    "volatile", "while",
];

pub struct LspState {
    pub docs: HashMap<String, String>,
    pub cpp: CppWorkspaceIndex,
    pub shutdown: bool,
    pub enable_compiler_diag: bool,
}

impl Default for LspState {
    fn default() -> Self {
        Self {
            docs: HashMap::new(),
            cpp: CppWorkspaceIndex::default(),
            shutdown: false,
            enable_compiler_diag: true,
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

/// Runs real compiler syntax/type checking on an in-memory C/C++ buffer via stdin piping.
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

    let cc = cpp.compile_cmd_for(file_path);
    let compiler = if let Some(entry) = cc {
        entry.compiler.clone()
    } else if is_c {
        if which("clang").is_some() {
            "clang".into()
        } else if which("gcc").is_some() {
            "gcc".into()
        } else {
            return Vec::new();
        }
    } else if which("clang++").is_some() {
        "clang++".into()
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
        if !entry.directory.is_empty() && std::path::Path::new(&entry.directory).is_dir() {
            cmd.current_dir(&entry.directory);
        }
    } else if !is_c {
        cmd.arg("-std=c++20");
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
    parse_compiler_diagnostics(&stderr)
}

/// Parses Clang/GCC `-fsyntax-only` stderr lines into LSP Diagnostic JSON objects.
pub fn parse_compiler_diagnostics(stderr: &str) -> Vec<Json> {
    let mut diags = Vec::new();
    for raw in stderr.lines() {
        let line = raw.trim();
        // Match `<stdin>:LINE:COL: error|warning|note: MESSAGE` or `file:LINE:COL: ...`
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

/// Computes LSP diagnostics for a `kaon.build` / `meson.build` document.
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
// Cursor Helpers
// ---------------------------------------------------------------------------

fn word_at(text: &str, line: usize, ch: usize) -> Option<String> {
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
    if start < end { Some(l[start..end].to_string()) } else { None }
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

/// Extracts `(func_name, active_param_index)` for an enclosing call like `foo(a, b` at cursor.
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
        SYM_NAMESPACE => 9,  // Module
        SYM_CLASS => 7,      // Class
        SYM_STRUCT => 22,    // Struct
        SYM_ENUM => 13,      // Enum
        SYM_FUNCTION => 3,   // Function
        SYM_METHOD => 2,     // Method
        _ => 21,             // Constant/Macro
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

// ---------------------------------------------------------------------------
// Core LSP Message Handler
// ---------------------------------------------------------------------------

/// Processes a single LSP JSON-RPC request/notification and returns responses/notifications to emit.
pub fn handle_message(msg: &Json, state: &mut LspState) -> Vec<Json> {
    let method = msg["method"].as_str().unwrap_or_default();
    let id = &msg["id"];
    let mut out = Vec::new();

    match method {
        "initialize" => {
            // Discover workspace root and index C/C++ project in parallel.
            let root = msg["params"]["rootUri"]
                .as_str()
                .map(uri_to_path)
                .or_else(|| msg["params"]["rootPath"].as_str().map(|s| normalize(&slashes(s))))
                .unwrap_or_default();
            if !root.is_empty() {
                state.cpp = CppWorkspaceIndex::new(&root);
                state.cpp.index_workspace();
            }
            out.push(json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "result": {
                    "capabilities": {
                        "textDocumentSync": 1,
                        "hoverProvider": true,
                        "completionProvider": {
                            "triggerCharacters": [".", ":", ">", "\"", "/", "(", ","]
                        },
                        "signatureHelpProvider": {
                            "triggerCharacters": ["(", ","]
                        },
                        "definitionProvider": true,
                        "referencesProvider": true,
                        "documentSymbolProvider": true,
                        "workspaceSymbolProvider": true,
                        "documentFormattingProvider": true
                    },
                    "serverInfo": {
                        "name": "kaon-lsp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }));
        }
        "shutdown" => {
            state.shutdown = true;
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": Json::Null}));
        }
        "textDocument/didOpen" => {
            if let (Some(uri), Some(text)) = (
                msg["params"]["textDocument"]["uri"].as_str(),
                msg["params"]["textDocument"]["text"].as_str(),
            ) {
                state.docs.insert(uri.to_string(), text.to_string());
                let path = uri_to_path(uri);
                let diags = if is_cpp_file(&path) {
                    state.cpp.update_file(&path, text);
                    if state.enable_compiler_diag {
                        run_cpp_diagnostics(&path, text, &state.cpp)
                    } else {
                        Vec::new()
                    }
                } else {
                    analyze_document(uri, text)
                };
                out.push(json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {"uri": uri, "diagnostics": diags}
                }));
            }
        }
        "textDocument/didChange" => {
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                if let Some(text) = msg["params"]["contentChanges"][0]["text"].as_str() {
                    state.docs.insert(uri.to_string(), text.to_string());
                    let path = uri_to_path(uri);
                    let diags = if is_cpp_file(&path) {
                        state.cpp.update_file(&path, text);
                        if state.enable_compiler_diag {
                            run_cpp_diagnostics(&path, text, &state.cpp)
                        } else {
                            Vec::new()
                        }
                    } else {
                        analyze_document(uri, text)
                    };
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
                if let Some(text) = state.docs.get(uri).cloned() {
                    let path = uri_to_path(uri);
                    let diags = if is_cpp_file(&path) {
                        state.cpp.update_file(&path, &text);
                        if state.enable_compiler_diag {
                            run_cpp_diagnostics(&path, &text, &state.cpp)
                        } else {
                            Vec::new()
                        }
                    } else {
                        analyze_document(uri, &text)
                    };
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
                state.docs.remove(uri);
            }
        }
        "textDocument/hover" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let hover_md = state.docs.get(uri).and_then(|t| {
                if is_cpp_file(&path) {
                    if let Some(w) = word_at(t, line, ch) {
                        if let Some(sym) = state.cpp.find_definitions(&w, &path).first() {
                            return Some(format_cpp_hover(sym));
                        }
                    }
                    // Show active compile flags when hovering on `#include` line.
                    if let Some(fi) = state.cpp.files.get(&path) {
                        if let Some(inc) = fi.includes.iter().find(|i| i.line == line) {
                            let target = inc.resolved.as_deref().unwrap_or("(system / unresolved)");
                            let flags = state
                                .cpp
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
        "textDocument/completion" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut items = Vec::new();
            if is_cpp_file(&path) {
                let prefix = state
                    .docs
                    .get(uri)
                    .and_then(|t| word_at(t, line, ch))
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let mut seen = std::collections::HashSet::new();
                for sym in state.cpp.search_symbols(&prefix, 80) {
                    if seen.insert(sym.name.clone()) {
                        items.push(json!({
                            "label": sym.name,
                            "kind": sym_kind_to_completion_kind(sym.kind),
                            "detail": sym.signature,
                            "documentation": sym.doc
                        }));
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
        "textDocument/signatureHelp" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let result = if is_cpp_file(&path) {
                state.docs.get(uri).and_then(|t| {
                    let (fname, param_idx) = enclosing_call(t, line, ch)?;
                    let defs = state.cpp.find_definitions(&fname, &path);
                    if defs.is_empty() {
                        return None;
                    }
                    let sigs: Vec<Json> = defs
                        .iter()
                        .take(5)
                        .map(|s| {
                            json!({
                                "label": s.signature,
                                "documentation": s.doc
                            })
                        })
                        .collect();
                    Some(json!({
                        "signatures": sigs,
                        "activeSignature": 0,
                        "activeParameter": param_idx
                    }))
                })
            } else {
                None
            };
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result.unwrap_or(Json::Null)}));
        }
        "textDocument/documentSymbol" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let mut syms = Vec::new();
            if is_cpp_file(&path) {
                if let Some(fi) = state.cpp.files.get(&path) {
                    for s in &fi.symbols {
                        syms.push(json!({
                            "name": s.name,
                            "detail": s.signature,
                            "kind": s.kind,
                            "range": {"start": {"line": s.line, "character": 0}, "end": {"line": s.line, "character": s.end_col.max(s.col + 1)}},
                            "selectionRange": {"start": {"line": s.line, "character": s.col}, "end": {"line": s.line, "character": s.end_col}}
                        }));
                    }
                }
            } else if let Some(text) = state.docs.get(uri) {
                if let Ok(stmts) = parse::parse(text) {
                    collect_build_symbols(&stmts, &mut syms);
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": syms}));
        }
        "workspace/symbol" => {
            let query = msg["params"]["query"].as_str().unwrap_or_default();
            let syms: Vec<Json> = state
                .cpp
                .search_symbols(query, 100)
                .into_iter()
                .map(|s| {
                    json!({
                        "name": s.qualified,
                        "kind": s.kind,
                        "location": {
                            "uri": path_to_uri(&s.file),
                            "range": {
                                "start": {"line": s.line, "character": s.col},
                                "end": {"line": s.line, "character": s.end_col}
                            }
                        }
                    })
                })
                .collect();
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": syms}));
        }
        "textDocument/definition" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let loc = if is_cpp_file(&path) {
                // 1. Check `#include` line jump first.
                let inc_jump = state.cpp.files.get(&path).and_then(|fi| {
                    fi.includes
                        .iter()
                        .find(|inc| inc.line == line)
                        .and_then(|inc| inc.resolved.as_ref())
                        .map(|target| {
                            json!({
                                "uri": path_to_uri(target),
                                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
                            })
                        })
                });
                inc_jump.or_else(|| {
                    let text = state.docs.get(uri)?;
                    let w = word_at(text, line, ch)?;
                    let defs = state.cpp.find_definitions(&w, &path);
                    let sym = defs.first()?;
                    Some(json!({
                        "uri": path_to_uri(&sym.file),
                        "range": {
                            "start": {"line": sym.line, "character": sym.col},
                            "end": {"line": sym.line, "character": sym.end_col}
                        }
                    }))
                })
            } else {
                state.docs.get(uri).and_then(|t| {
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
        "textDocument/references" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0) as usize;
            let ch = msg["params"]["position"]["character"].as_u64().unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            let mut locs = Vec::new();
            if is_cpp_file(&path) {
                if let Some(w) = state.docs.get(uri).and_then(|t| word_at(t, line, ch)) {
                    let live: HashMap<String, String> = state
                        .docs
                        .iter()
                        .map(|(u, txt)| (uri_to_path(u), txt.clone()))
                        .collect();
                    for (f, ln, col, end_col) in state.cpp.find_references(&w, &live) {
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
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": locs}));
        }
        "textDocument/formatting" => {
            let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or_default();
            let path = uri_to_path(uri);
            let edits = state.docs.get(uri).and_then(|t| {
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

/// Runs the polyglot LSP server over stdin/stdout until `exit` or EOF.
pub fn run_lsp() -> Result<u8, String> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut state = LspState::default();

    while let Some(raw) = read_lsp_message(&mut reader) {
        let Ok(msg) = json::from_str::<Json>(&raw) else { continue };
        if msg["method"].as_str() == Some("exit") {
            return Ok(u8::from(!state.shutdown));
        }
        for resp in handle_message(&msg, &mut state) {
            write_lsp_message(&mut writer, &resp);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_initialize_diagnostics_hover_and_formatting() {
        let mut state = LspState::default();
        state.enable_compiler_diag = false;

        let init = handle_message(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}), &mut state);
        assert_eq!(init.len(), 1);
        assert_eq!(init[0]["result"]["serverInfo"]["name"].as_str(), Some("kaon-lsp"));
        assert_eq!(init[0]["result"]["capabilities"]["referencesProvider"].as_bool(), Some(true));
        assert_eq!(init[0]["result"]["capabilities"]["workspaceSymbolProvider"].as_bool(), Some(true));

        let uri = "file:///tmp/kaon.build";
        let open = handle_message(
            &json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {"textDocument": {"uri": uri, "text": "project('x','c')\nexecutable('a','a.c')\n"}}
            }),
            &mut state,
        );
        assert_eq!(open[0]["params"]["diagnostics"].as_array().unwrap().len(), 0);

        let hov = handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "textDocument/hover",
                "params": {"textDocument": {"uri": uri}, "position": {"line": 1, "character": 3}}
            }),
            &mut state,
        );
        assert!(hov[0]["result"]["contents"]["value"].as_str().unwrap().contains("executable("));

        let fmt = handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "textDocument/formatting",
                "params": {"textDocument": {"uri": uri}}
            }),
            &mut state,
        );
        let new_text = fmt[0]["result"][0]["newText"].as_str().unwrap();
        assert!(new_text.contains("project('x', 'c')"));
    }

    #[test]
    fn lsp_cpp_definition_hover_references_signature_and_formatting() {
        let mut state = LspState::default();
        state.enable_compiler_diag = false;

        let h_uri = "file:///proj/math.hpp";
        let c_uri = "file:///proj/main.cpp";
        let h_src = "/// Multiplies two ints.\nint mul(int a, int b) { return a * b; }\n";
        let c_src = "#include \"math.hpp\"\nint main() {\nint r = mul(3, 4);\nreturn r;\n}\n";

        handle_message(
            &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": h_uri, "text": h_src}}}),
            &mut state,
        );
        handle_message(
            &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": c_uri, "text": c_src}}}),
            &mut state,
        );

        // Cross-file Go-to-Definition on `mul` in main.cpp -> math.hpp:1
        let def = handle_message(
            &json!({"jsonrpc": "2.0", "id": 10, "method": "textDocument/definition", "params": {"textDocument": {"uri": c_uri}, "position": {"line": 2, "character": 9}}}),
            &mut state,
        );
        assert!(def[0]["result"]["uri"].as_str().unwrap().ends_with("math.hpp"));
        assert_eq!(def[0]["result"]["range"]["start"]["line"].as_u64(), Some(1));

        // Cross-file Hover on `mul` shows doc comment + signature
        let hov = handle_message(
            &json!({"jsonrpc": "2.0", "id": 11, "method": "textDocument/hover", "params": {"textDocument": {"uri": c_uri}, "position": {"line": 2, "character": 9}}}),
            &mut state,
        );
        let md = hov[0]["result"]["contents"]["value"].as_str().unwrap();
        assert!(md.contains("int mul(int a, int b)"));
        assert!(md.contains("Multiplies two ints."));

        // Cross-file References finds both definition in math.hpp and call in main.cpp
        let refs = handle_message(
            &json!({"jsonrpc": "2.0", "id": 12, "method": "textDocument/references", "params": {"textDocument": {"uri": c_uri}, "position": {"line": 2, "character": 9}}}),
            &mut state,
        );
        assert_eq!(refs[0]["result"].as_array().unwrap().len(), 2);

        // Signature Help inside `mul(3, 4)`
        let sig = handle_message(
            &json!({"jsonrpc": "2.0", "id": 13, "method": "textDocument/signatureHelp", "params": {"textDocument": {"uri": c_uri}, "position": {"line": 2, "character": 15}}}),
            &mut state,
        );
        assert_eq!(sig[0]["result"]["activeParameter"].as_u64(), Some(1));
        assert!(sig[0]["result"]["signatures"][0]["label"].as_str().unwrap().contains("int mul"));

        // Workspace Symbol search
        let ws = handle_message(
            &json!({"jsonrpc": "2.0", "id": 14, "method": "workspace/symbol", "params": {"query": "mul"}}),
            &mut state,
        );
        assert_eq!(ws[0]["result"].as_array().unwrap().len(), 1);

        // C++ Formatting via LSP
        let fmt = handle_message(
            &json!({"jsonrpc": "2.0", "id": 15, "method": "textDocument/formatting", "params": {"textDocument": {"uri": c_uri}}}),
            &mut state,
        );
        let formatted = fmt[0]["result"][0]["newText"].as_str().unwrap();
        assert!(formatted.contains("  int r = mul(3, 4);"));
    }

    #[test]
    fn parses_clang_syntax_only_diagnostics() {
        let stderr = "<stdin>:4:12: error: use of undeclared identifier 'foo'\n<stdin>:7:5: warning: unused variable 'x'\n";
        let diags = parse_compiler_diagnostics(stderr);
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0]["severity"].as_u64(), Some(1));
        assert_eq!(diags[0]["range"]["start"]["line"].as_u64(), Some(3));
        assert_eq!(diags[1]["severity"].as_u64(), Some(2));
    }
}
