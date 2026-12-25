//! Zero-dependency Language Server Protocol (LSP) for `kaon.build` / `meson.build` / `kaon.options`.
//!
//! Runs over stdio JSON-RPC 2.0 using Kaon's built-in SIMD JSON engine (`src/json.rs`),
//! real parser (`src/parse.rs`), and formatter (`src/fmt.rs`).

use crate::json;
use crate::json::Value as Json;
use crate::parse::{self, Expr, ExprKind, Stmt};
use crate::util::{dirname, is_file, join, normalize, slashes};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};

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

fn uri_to_path(uri: &str) -> String {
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

fn path_to_uri(path: &str) -> String {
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

fn collect_symbols(stmts: &[Stmt], out: &mut Vec<Json>) {
    for st in stmts {
        match st {
            Stmt::Assign(name, expr) => {
                let l = expr.line.saturating_sub(1);
                out.push(json!({
                    "name": name,
                    "kind": 13, // Variable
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
                        "kind": 12, // Function
                        "range": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": 80}},
                        "selectionRange": {"start": {"line": l, "character": 0}, "end": {"line": l, "character": func.len()}}
                    }));
                }
            }
            Stmt::If(branches, else_b) => {
                for (_, body) in branches {
                    collect_symbols(body, out);
                }
                collect_symbols(else_b, out);
            }
            Stmt::Foreach(_, _, body) => collect_symbols(body, out),
            _ => {}
        }
    }
}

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

/// Processes a single LSP JSON-RPC request/notification and returns optional responses to emit.
pub fn handle_message(msg: &Json, docs: &mut HashMap<String, String>, shutdown: &mut bool) -> Vec<Json> {
    let method = msg["method"].as_str().unwrap_or_default();
    let id = &msg["id"];
    let mut out = Vec::new();

    match method {
        "initialize" => {
            out.push(json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "result": {
                    "capabilities": {
                        "textDocumentSync": 1,
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "documentSymbolProvider": true,
                        "documentFormattingProvider": true,
                        "completionProvider": {
                            "triggerCharacters": [".", ":"]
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
            *shutdown = true;
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": null}));
        }
        "textDocument/didOpen" => {
            if let (Some(uri), Some(text)) = (
                msg["params"]["textDocument"]["uri"].as_str(),
                msg["params"]["textDocument"]["text"].as_str(),
            ) {
                docs.insert(uri.to_string(), text.to_string());
                let diags = analyze_document(uri, text);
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
                    docs.insert(uri.to_string(), text.to_string());
                    let diags = analyze_document(uri, text);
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
                docs.remove(uri);
            }
        }
        "textDocument/documentSymbol" => {
            let mut syms = Vec::new();
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                if let Some(text) = docs.get(uri) {
                    if let Ok(stmts) = parse::parse(text) {
                        collect_symbols(&stmts, &mut syms);
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": syms}));
        }
        "textDocument/hover" => {
            let mut res = Json::Null;
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                let line = msg["params"]["position"]["line"].as_i64().unwrap_or(0) as usize;
                let ch = msg["params"]["position"]["character"].as_i64().unwrap_or(0) as usize;
                if let Some(text) = docs.get(uri) {
                    if let Some(word) = word_at(text, line, ch) {
                        if let Some((_, doc)) = BUILTIN_DOCS.iter().find(|(k, _)| *k == word) {
                            res = json!({"contents": {"kind": "markdown", "value": doc}});
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": res}));
        }
        "textDocument/definition" => {
            let mut res = Json::Null;
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                let line = msg["params"]["position"]["line"].as_i64().unwrap_or(0) as usize;
                let ch = msg["params"]["position"]["character"].as_i64().unwrap_or(0) as usize;
                if let Some(text) = docs.get(uri) {
                    if let Some(s) = string_at(text, line, ch) {
                        let uri_path = uri_to_path(uri);
                        let base = dirname(&uri_path);
                        let target = join(base, &s);
                        let candidate = if is_file(&target) {
                            Some(target)
                        } else if is_file(&join(&target, "kaon.build")) {
                            Some(join(&target, "kaon.build"))
                        } else if is_file(&join(&target, "meson.build")) {
                            Some(join(&target, "meson.build"))
                        } else {
                            None
                        };
                        if let Some(p) = candidate {
                            res = json!({
                                "uri": path_to_uri(&p),
                                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
                            });
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": res}));
        }
        "textDocument/completion" => {
            let mut items = Vec::new();
            for (name, doc) in BUILTIN_DOCS {
                items.push(json!({"label": name, "kind": 3, "detail": doc}));
            }
            for kw in COMMON_KWARGS {
                items.push(json!({"label": format!("{kw}: "), "kind": 5, "detail": "keyword argument"}));
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": items}));
        }
        "textDocument/formatting" => {
            let mut edits = Vec::new();
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                if let Some(text) = docs.get(uri) {
                    if let Ok(formatted) = crate::fmt::format_source(text) {
                        if formatted != *text {
                            let last_line = text.lines().count();
                            edits.push(json!({
                                "range": {
                                    "start": {"line": 0, "character": 0},
                                    "end": {"line": last_line + 1, "character": 0}
                                },
                                "newText": formatted
                            }));
                        }
                    }
                }
            }
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": edits}));
        }
        _ => {
            if !id.is_null() {
                out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": null}));
            }
        }
    }
    out
}

/// `kaon lsp` — runs the stdio JSON-RPC 2.0 Language Server.
pub fn run_lsp() -> Result<u8, String> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut docs: HashMap<String, String> = HashMap::new();
    let mut shutdown = false;

    while let Some(body) = read_lsp_message(&mut reader) {
        let Ok(msg) = json::from_str::<Json>(&body) else { continue };
        if msg["method"].as_str() == Some("exit") {
            return Ok(u8::from(!shutdown));
        }
        for resp in handle_message(&msg, &mut docs, &mut shutdown) {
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
        let mut docs = HashMap::new();
        let mut shutdown = false;

        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        let res = handle_message(&init, &mut docs, &mut shutdown);
        assert_eq!(res[0]["result"]["serverInfo"]["name"].as_str(), Some("kaon-lsp"));

        let open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": "file:///tmp/kaon.build",
                    "text": "project('demo','cpp')\nexecutable('a','a.cpp')\n"
                }
            }
        });
        let diag_res = handle_message(&open, &mut docs, &mut shutdown);
        assert_eq!(diag_res[0]["method"].as_str(), Some("textDocument/publishDiagnostics"));
        assert_eq!(diag_res[0]["params"]["diagnostics"].as_array().unwrap().len(), 0);

        let hover = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/hover",
            "params": {"textDocument": {"uri": "file:///tmp/kaon.build"}, "position": {"line": 1, "character": 3}}
        });
        let hres = handle_message(&hover, &mut docs, &mut shutdown);
        assert!(hres[0]["result"]["contents"]["value"].as_str().unwrap().contains("executable"));

        let fmt = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/formatting",
            "params": {"textDocument": {"uri": "file:///tmp/kaon.build"}}
        });
        let fres = handle_message(&fmt, &mut docs, &mut shutdown);
        assert_eq!(
            fres[0]["result"][0]["newText"].as_str(),
            Some("project('demo', 'cpp')\nexecutable('a', 'a.cpp')\n")
        );
    }
}
