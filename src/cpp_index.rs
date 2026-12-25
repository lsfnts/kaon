//! Zero-dependency parallel C/C++/ObjC workspace symbol, include, and reference indexer.
//!
//! Powers Kaon's built-in C/C++ LSP (`src/lsp.rs`) without external language servers (`clice`/`clangd`):
//! - Reads `compile_commands.json` for exact per-TU compiler, `-I`, `-isystem`, `-D`, and `-std=` flags
//! - Parallel multi-threaded workspace indexing of classes, structs, enums, namespaces, functions,
//!   methods, macros, and `using`/`typedef` aliases with preceding doc comments
//! - Incremental single-file re-indexing on live editor edits (`didOpen` / `didChange`)
//! - Cross-file Go-to-Definition, Find-All-References, Workspace Symbols, and Include Resolution

use crate::fmt::is_cpp_file;
use crate::json::{self, Value as Json};
use crate::util::{dirname, is_file, join, normalize, slashes};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

/// LSP SymbolKind numeric codes.
pub const SYM_NAMESPACE: i64 = 3;
pub const SYM_CLASS: i64 = 5;
pub const SYM_METHOD: i64 = 6;
pub const SYM_ENUM: i64 = 10;
pub const SYM_FUNCTION: i64 = 12;
pub const SYM_CONSTANT: i64 = 14;
pub const SYM_STRUCT: i64 = 23;
pub const SYM_TYPE_PARAM: i64 = 26;

#[derive(Clone, Debug)]
pub struct CppSymbol {
    pub name: String,
    pub qualified: String,
    pub kind: i64,
    pub file: String,
    pub line: usize, // 0-based
    pub col: usize,
    pub end_col: usize,
    pub signature: String,
    pub doc: String,
    pub is_definition: bool,
}

#[derive(Clone, Debug)]
pub struct IncludeRef {
    pub line: usize,
    pub header: String,
    pub is_system: bool,
    pub resolved: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CompileCmd {
    pub directory: String,
    pub file: String,
    pub compiler: String,
    pub args: Vec<String>,
    pub include_dirs: Vec<String>,
    pub defines: Vec<String>,
    pub std_flag: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct FileIndex {
    pub symbols: Vec<CppSymbol>,
    pub includes: Vec<IncludeRef>,
}

#[derive(Default)]
pub struct CppWorkspaceIndex {
    pub root: String,
    pub files: HashMap<String, FileIndex>,
    /// Fast lookup: unqualified symbol name -> list of `(file_path, symbol_index)`
    pub by_name: HashMap<String, Vec<(String, usize)>>,
    /// Per-file compile commands keyed by normalized lowercase path (on Windows) or normalized path.
    pub compile_db: HashMap<String, CompileCmd>,
    /// Union of all `-I` / `-isystem` directories across the workspace.
    pub all_include_dirs: Vec<String>,
    pub indexed: bool,
}

fn path_key(p: &str) -> String {
    let n = normalize(&slashes(p));
    if cfg!(windows) { n.to_ascii_lowercase() } else { n }
}

impl CppWorkspaceIndex {
    pub fn new(root: &str) -> Self {
        Self {
            root: normalize(&slashes(root)),
            ..Default::default()
        }
    }

    /// Loads `compile_commands.json` from common build locations and indexes all workspace C/C++ files in parallel.
    pub fn index_workspace(&mut self) {
        if self.root.is_empty() || !Path::new(&self.root).is_dir() {
            return;
        }
        self.load_compile_commands();

        let mut source_files = Vec::new();
        collect_cpp_files(&self.root, &mut source_files);
        source_files.sort();
        source_files.dedup();

        let inc_dirs = &self.all_include_dirs;
        let root = &self.root;
        let threads = std::thread::available_parallelism()
            .map_or(4, |p| p.get())
            .min(source_files.len().max(1))
            .min(16);

        let chunk_size = (source_files.len() + threads - 1) / threads.max(1);
        let mut results: Vec<(String, FileIndex)> = Vec::with_capacity(source_files.len());

        if source_files.len() <= 8 || threads <= 1 {
            for f in &source_files {
                if let Ok(text) = fs::read_to_string(f) {
                    results.push((f.clone(), index_cpp_text(f, &text, inc_dirs, root)));
                }
            }
        } else {
            let chunks: Vec<&[String]> = source_files.chunks(chunk_size.max(1)).collect();
            let partial: Vec<Vec<(String, FileIndex)>> = std::thread::scope(|s| {
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|ch| {
                        s.spawn(move || {
                            let mut local = Vec::with_capacity(ch.len());
                            for f in ch {
                                if let Ok(text) = fs::read_to_string(f) {
                                    local.push((f.clone(), index_cpp_text(f, &text, inc_dirs, root)));
                                }
                            }
                            local
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
            });
            for part in partial {
                results.extend(part);
            }
        }

        self.files.clear();
        self.by_name.clear();
        for (f, idx) in results {
            self.insert_file_index(f, idx);
        }
        self.indexed = true;
    }

    /// Re-indexes a single file from its live editor buffer (milliseconds).
    pub fn update_file(&mut self, file: &str, text: &str) {
        let norm = normalize(&slashes(file));
        let idx = index_cpp_text(&norm, text, &self.all_include_dirs, &self.root);
        // Remove old symbol references for this file from `by_name`.
        if let Some(old) = self.files.remove(&norm) {
            for sym in &old.symbols {
                if let Some(list) = self.by_name.get_mut(&sym.name) {
                    list.retain(|(f, _)| f != &norm);
                }
            }
        }
        self.insert_file_index(norm, idx);
    }

    fn insert_file_index(&mut self, file: String, idx: FileIndex) {
        for (i, sym) in idx.symbols.iter().enumerate() {
            self.by_name.entry(sym.name.clone()).or_default().push((file.clone(), i));
        }
        self.files.insert(file, idx);
    }

    /// Finds the `compile_commands.json` entry for a source file (or nearest TU in the same dir for headers).
    pub fn compile_cmd_for(&self, file: &str) -> Option<&CompileCmd> {
        let k = path_key(file);
        if let Some(c) = self.compile_db.get(&k) {
            return Some(c);
        }
        // For headers, borrow flags from a TU in the same directory or any TU in the DB.
        let dir = path_key(dirname(file));
        self.compile_db
            .values()
            .find(|c| path_key(dirname(&c.file)) == dir)
            .or_else(|| self.compile_db.values().next())
    }

    /// Resolves candidate definitions for a symbol name, prioritizing definitions over declarations
    /// and same-file or directly-included headers first.
    pub fn find_definitions(&self, name: &str, current_file: &str) -> Vec<&CppSymbol> {
        let Some(entries) = self.by_name.get(name) else {
            return Vec::new();
        };
        let norm_cur = normalize(&slashes(current_file));
        let included: HashSet<String> = self
            .files
            .get(&norm_cur)
            .map(|fi| fi.includes.iter().filter_map(|inc| inc.resolved.clone()).collect())
            .unwrap_or_default();

        let mut scored: Vec<(u8, &CppSymbol)> = entries
            .iter()
            .filter_map(|(f, idx)| self.files.get(f)?.symbols.get(*idx))
            .map(|sym| {
                let mut rank = 4u8;
                if sym.is_definition {
                    rank = rank.saturating_sub(2);
                }
                if sym.file == norm_cur || included.contains(&sym.file) {
                    rank = rank.saturating_sub(1);
                }
                (rank, sym)
            })
            .collect();
        scored.sort_by_key(|(r, _)| *r);
        scored.into_iter().map(|(_, s)| s).collect()
    }

    /// Searches all workspace symbols matching a query substring (case-insensitive).
    pub fn search_symbols(&self, query: &str, limit: usize) -> Vec<&CppSymbol> {
        let q = query.to_ascii_lowercase();
        let mut out = Vec::new();
        for fi in self.files.values() {
            for sym in &fi.symbols {
                if q.is_empty()
                    || sym.name.to_ascii_lowercase().contains(&q)
                    || sym.qualified.to_ascii_lowercase().contains(&q)
                {
                    out.push(sym);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// Finds all identifier references `(file, line, col, end_col)` across the workspace and live buffers.
    pub fn find_references(
        &self,
        ident: &str,
        live_buffers: &HashMap<String, String>,
    ) -> Vec<(String, usize, usize, usize)> {
        if ident.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen_files = HashSet::new();
        for (file, text) in live_buffers {
            if is_cpp_file(file) {
                let norm = normalize(&slashes(file));
                scan_ident_refs(&norm, text, ident, &mut out);
                seen_files.insert(norm);
            }
        }
        for file in self.files.keys() {
            if seen_files.contains(file) {
                continue;
            }
            if let Ok(text) = fs::read_to_string(file) {
                scan_ident_refs(file, &text, ident, &mut out);
            }
        }
        out
    }

    fn load_compile_commands(&mut self) {
        let mut candidates = vec![
            join(&self.root, "compile_commands.json"),
            join(&self.root, "build/default/compile_commands.json"),
            join(&self.root, "build/compile_commands.json"),
            join(&self.root, "builddir/compile_commands.json"),
        ];
        // Also check any immediate subdirectory under `build/`.
        let build_dir = join(&self.root, "build");
        if let Ok(entries) = fs::read_dir(&build_dir) {
            for e in entries.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    candidates.push(join(&join(&build_dir, &e.file_name().to_string_lossy()), "compile_commands.json"));
                }
            }
        }

        let Some(cc_path) = candidates.into_iter().find(|p| is_file(p)) else {
            return;
        };
        let Ok(text) = fs::read_to_string(&cc_path) else { return };
        let Ok(val) = json::from_str::<Json>(&text) else { return };
        let Some(arr) = val.as_array() else { return };

        let mut inc_set = HashSet::new();
        for item in arr {
            let dir = item["directory"].as_str().unwrap_or(&self.root).to_string();
            let file_raw = item["file"].as_str().unwrap_or_default();
            if file_raw.is_empty() {
                continue;
            }
            let file = if Path::new(file_raw).is_absolute() {
                normalize(&slashes(file_raw))
            } else {
                normalize(&slashes(&join(&dir, file_raw)))
            };
            let argv: Vec<String> = if let Some(a) = item["arguments"].as_array() {
                a.iter().filter_map(|v| v.as_str().map(String::from)).collect()
            } else if let Some(cmd) = item["command"].as_str() {
                split_cmd_simple(cmd)
            } else {
                continue;
            };
            if argv.is_empty() {
                continue;
            }

            // Skip optional compiler launcher prefix (`lithify`, `ccache`, `sccache`).
            let mut idx = 0;
            let base0 = slashes(&argv[0]);
            let stem0 = base0.rsplit('/').next().unwrap_or(&base0).trim_end_matches(".exe");
            if matches!(stem0, "lithify" | "ccache" | "sccache") && argv.len() > 1 {
                idx = 1;
            }
            let compiler = argv[idx].clone();
            let mut include_dirs = Vec::new();
            let mut defines = Vec::new();
            let mut std_flag = None;
            let mut clean_args = Vec::new();

            let mut i = idx + 1;
            while i < argv.len() {
                let a = &argv[i];
                if a == "-I" || a == "-isystem" || a == "-iquote" {
                    if let Some(next) = argv.get(i + 1) {
                        let resolved = if Path::new(next).is_absolute() {
                            normalize(&slashes(next))
                        } else {
                            normalize(&slashes(&join(&dir, next)))
                        };
                        include_dirs.push(resolved.clone());
                        inc_set.insert(resolved.clone());
                        clean_args.push(a.clone());
                        clean_args.push(resolved);
                        i += 2;
                        continue;
                    }
                } else if let Some(p) = a.strip_prefix("-I") {
                    if !p.is_empty() {
                        let resolved = if Path::new(p).is_absolute() {
                            normalize(&slashes(p))
                        } else {
                            normalize(&slashes(&join(&dir, p)))
                        };
                        include_dirs.push(resolved.clone());
                        inc_set.insert(resolved.clone());
                        clean_args.push(format!("-I{resolved}"));
                        i += 1;
                        continue;
                    }
                } else if a == "-D" {
                    if let Some(next) = argv.get(i + 1) {
                        defines.push(next.clone());
                        clean_args.push("-D".into());
                        clean_args.push(next.clone());
                        i += 2;
                        continue;
                    }
                } else if let Some(d) = a.strip_prefix("-D") {
                    defines.push(d.to_string());
                    clean_args.push(a.clone());
                } else if a.starts_with("-std=") {
                    std_flag = Some(a.clone());
                    clean_args.push(a.clone());
                } else if a == "-o" || a == "-MF" || a == "-MT" || a == "-MQ" {
                    i += 2;
                    continue;
                } else if a == "-c" || a == "-MD" || a == "-MMD" || a == "-MP" {
                    i += 1;
                    continue;
                } else if a.starts_with("-W") || a.starts_with("-f") || a.starts_with("-m") || a.starts_with("--target") {
                    clean_args.push(a.clone());
                }
                i += 1;
            }

            let entry = CompileCmd {
                directory: normalize(&slashes(&dir)),
                file: file.clone(),
                compiler,
                args: clean_args,
                include_dirs,
                defines,
                std_flag,
            };
            self.compile_db.insert(path_key(&file), entry);
        }
        self.all_include_dirs = inc_set.into_iter().collect();
        self.all_include_dirs.sort();
    }
}

fn split_cmd_simple(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => in_q = !in_q,
            ' ' | '\t' if !in_q => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn collect_cpp_files(dir: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = normalize(&slashes(&join(dir, &name)));
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if !matches!(name.as_str(), ".git" | "build" | "builddir" | "target" | "node_modules" | ".cache") {
                collect_cpp_files(&path, out);
            }
        } else if is_cpp_file(&path) {
            out.push(path);
        }
    }
}

/// Indexes a single C/C++/ObjC file's symbols, doc comments, and `#include` targets.
pub fn index_cpp_text(file: &str, text: &str, include_dirs: &[String], root: &str) -> FileIndex {
    let mut symbols = Vec::new();
    let mut includes = Vec::new();
    let file_dir = dirname(file);

    let mut scope_stack: Vec<(Option<String>, usize)> = Vec::new(); // (scope_name, brace_depth_at_entry)
    let mut brace_depth: usize = 0;
    let mut doc_lines: Vec<String> = Vec::new();
    let mut in_block_comment = false;

    for (line_idx, raw) in text.lines().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();

        // Collect doc comments (`///`, `//!`, `/** ... */`).
        if in_block_comment {
            let cleaned = trimmed.trim_start_matches('*').trim_end_matches("*/").trim();
            if !cleaned.is_empty() {
                doc_lines.push(cleaned.to_string());
            }
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("///") || trimmed.starts_with("//!") {
            doc_lines.push(trimmed[3..].trim().to_string());
            continue;
        }
        if trimmed.starts_with("/**") {
            let body = trimmed[3..].trim();
            if let Some(end) = body.find("*/") {
                let c = body[..end].trim();
                if !c.is_empty() {
                    doc_lines.push(c.to_string());
                }
            } else {
                if !body.is_empty() {
                    doc_lines.push(body.to_string());
                }
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            if trimmed.is_empty() {
                doc_lines.clear();
            }
            continue;
        }

        // Preprocessor directives: `#include` and `#define`
        if trimmed.starts_with('#') {
            let after = trimmed[1..].trim_start();
            if let Some(rest) = after.strip_prefix("include") {
                let r = rest.trim();
                if let Some((hdr, is_sys)) = parse_include_target(r) {
                    let resolved = resolve_include(file_dir, &hdr, include_dirs, root);
                    includes.push(IncludeRef {
                        line: line_idx,
                        header: hdr,
                        is_system: is_sys,
                        resolved,
                    });
                }
            } else if let Some(rest) = after.strip_prefix("define") {
                let r = rest.trim_start();
                if let Some(name) = leading_ident(r) {
                    let col = line.find(name).unwrap_or(0);
                    symbols.push(CppSymbol {
                        name: name.to_string(),
                        qualified: name.to_string(),
                        kind: SYM_CONSTANT,
                        file: file.to_string(),
                        line: line_idx,
                        col,
                        end_col: col + name.len(),
                        signature: trimmed.to_string(),
                        doc: take_doc(&mut doc_lines),
                        is_definition: true,
                    });
                }
            }
            doc_lines.clear();
            continue;
        }

        let code = strip_line_comment(trimmed);
        let prefix = current_scope_prefix(&scope_stack);
        let mut entered_scope: Option<String> = None;

        // 1. Namespace: `namespace foo::bar {`
        if let Some(rest) = strip_kw(code, "namespace") {
            let name_part = rest.split(['{', ';']).next().unwrap_or("").trim();
            if !name_part.is_empty() && !name_part.contains('=') {
                let short = name_part.rsplit("::").next().unwrap_or(name_part);
                if is_valid_ident(short) {
                    let col = line.find(short).unwrap_or(0);
                    let qual = qualify(&prefix, name_part);
                    symbols.push(CppSymbol {
                        name: short.to_string(),
                        qualified: qual.clone(),
                        kind: SYM_NAMESPACE,
                        file: file.to_string(),
                        line: line_idx,
                        col,
                        end_col: col + short.len(),
                        signature: format!("namespace {name_part}"),
                        doc: take_doc(&mut doc_lines),
                        is_definition: true,
                    });
                    entered_scope = Some(name_part.to_string());
                }
            }
        }
        // 2. Class / Struct / Enum
        else if let Some((kind, name, is_def)) = parse_type_decl(code) {
            let col = line.find(&name).unwrap_or(0);
            let qual = qualify(&prefix, &name);
            let kw = match kind {
                SYM_CLASS => "class",
                SYM_STRUCT => "struct",
                _ => "enum",
            };
            symbols.push(CppSymbol {
                name: name.clone(),
                qualified: qual,
                kind,
                file: file.to_string(),
                line: line_idx,
                col,
                end_col: col + name.len(),
                signature: format!("{kw} {name}"),
                doc: take_doc(&mut doc_lines),
                is_definition: is_def,
            });
            if is_def && kind != SYM_ENUM {
                entered_scope = Some(name);
            }
        }
        // 3. `using Foo = ...;`
        else if let Some(rest) = strip_kw(code, "using") {
            if !rest.starts_with("namespace") {
                if let Some((lhs, _)) = rest.split_once('=') {
                    let name = lhs.trim();
                    if is_valid_ident(name) {
                        let col = line.find(name).unwrap_or(0);
                        symbols.push(CppSymbol {
                            name: name.to_string(),
                            qualified: qualify(&prefix, name),
                            kind: SYM_TYPE_PARAM,
                            file: file.to_string(),
                            line: line_idx,
                            col,
                            end_col: col + name.len(),
                            signature: code.to_string(),
                            doc: take_doc(&mut doc_lines),
                            is_definition: true,
                        });
                    }
                }
            }
        }
        // 4. Function or Method declaration / definition
        else if let Some((name, is_def, sig)) = parse_func_decl(code) {
            let col = line.find(&name).unwrap_or(0);
            let in_class = scope_stack.iter().any(|(s, _)| s.is_some());
            let kind = if in_class && !name.contains("::") { SYM_METHOD } else { SYM_FUNCTION };
            let short = name.rsplit("::").next().unwrap_or(&name).to_string();
            let qual = if name.contains("::") { name.clone() } else { qualify(&prefix, &short) };
            symbols.push(CppSymbol {
                name: short,
                qualified: qual,
                kind,
                file: file.to_string(),
                line: line_idx,
                col,
                end_col: col + name.len(),
                signature: sig,
                doc: take_doc(&mut doc_lines),
                is_definition: is_def,
            });
        }

        // Track brace depth for scope stack.
        let (opens, closes) = count_braces(code);
        if opens > 0 {
            if let Some(sc) = entered_scope {
                scope_stack.push((Some(sc), brace_depth + 1));
            }
        }
        brace_depth = brace_depth + opens;
        brace_depth = brace_depth.saturating_sub(closes);
        while let Some(&(_, d)) = scope_stack.last() {
            if brace_depth < d {
                scope_stack.pop();
            } else {
                break;
            }
        }
        if !code.starts_with("template") && !code.starts_with("[[") {
            doc_lines.clear();
        }
    }

    FileIndex { symbols, includes }
}

fn take_doc(lines: &mut Vec<String>) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        std::mem::take(lines).join("\n")
    }
}

fn current_scope_prefix(stack: &[(Option<String>, usize)]) -> String {
    stack
        .iter()
        .filter_map(|(s, _)| s.as_deref())
        .collect::<Vec<_>>()
        .join("::")
}

fn qualify(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}::{name}")
    }
}

fn strip_line_comment(s: &str) -> &str {
    let b = s.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' && (i == 0 || b[i - 1] != b'\\') {
            in_str = !in_str;
        } else if !in_str && b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            return s[..i].trim_end();
        }
        i += 1;
    }
    s.trim_end()
}

fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    if rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn leading_ident(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return None;
    }
    let mut i = 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    Some(&s[..i])
}

fn is_valid_ident(s: &str) -> bool {
    !s.is_empty()
        && leading_ident(s) == Some(s)
        && !matches!(
            s,
            "if" | "else" | "for" | "while" | "switch" | "case" | "return" | "catch" | "try" | "sizeof" | "alignof" | "decltype" | "static_assert" | "delete" | "new"
        )
}

fn parse_type_decl(code: &str) -> Option<(i64, String, bool)> {
    let mut s = code;
    if s.starts_with("template") {
        if let Some(gt) = s.find('>') {
            s = s[gt + 1..].trim_start();
        }
    }
    let (kind, rest) = if let Some(r) = strip_kw(s, "class") {
        (SYM_CLASS, r)
    } else if let Some(r) = strip_kw(s, "struct") {
        (SYM_STRUCT, r)
    } else if let Some(r) = strip_kw(s, "enum") {
        let r2 = strip_kw(r, "class").or_else(|| strip_kw(r, "struct")).unwrap_or(r);
        (SYM_ENUM, r2)
    } else {
        return None;
    };
    // Skip attributes or export macros like `API_EXPORT Foo`
    let mut tok = rest.split([':', '{', ';', '<', ' ', '\t']).filter(|t| !t.is_empty());
    let first = tok.next()?;
    let name = if first.chars().all(|c| c.is_ascii_uppercase() || c == '_') && first.len() > 2 {
        tok.next().unwrap_or(first)
    } else {
        first
    };
    if !is_valid_ident(name) {
        return None;
    }
    let is_def = code.contains('{') || !code.ends_with(';');
    Some((kind, name.to_string(), is_def))
}

fn parse_func_decl(code: &str) -> Option<(String, bool, String)> {
    // Reject control flow statements, assignments, returns, and pure expressions.
    for kw in ["if", "else", "for", "while", "switch", "return", "catch", "case", "typedef", "friend", "delete", "co_return", "co_await"] {
        if strip_kw(code, kw).is_some() {
            return None;
        }
    }
    let lparen = code.find('(')?;
    let rparen = code.rfind(')')?;
    if rparen < lparen {
        return None;
    }
    let before = code[..lparen].trim();
    if before.is_empty() || before.contains('=') || before.contains('.') || before.contains("->") {
        return None;
    }
    // Extract function name (last whitespace-delimited token before `(`; supports `Class::method` and `~Dtor`).
    let raw_name = before.split_whitespace().last()?;
    let name = raw_name.trim_start_matches(['*', '&']);
    let check_part = name.rsplit("::").next().unwrap_or(name).trim_start_matches('~');
    if !is_valid_ident(check_part) {
        return None;
    }
    // Must either have a return type before the name, or be a qualified ctor/dtor (`Foo::Foo` / `~Foo`).
    let has_prefix = before.len() > raw_name.len();
    let is_ctor_dtor = name.contains("::") || name.starts_with('~');
    if !has_prefix && !is_ctor_dtor {
        return None;
    }
    // Must end with `{`, `;`, `const`, `override`, `final`, `noexcept`, or `= 0` / `= default`.
    let after = code[rparen + 1..].trim();
    let looks_like_fn = after.is_empty()
        || after.starts_with('{')
        || after.starts_with(';')
        || after.starts_with("const")
        || after.starts_with("noexcept")
        || after.starts_with("override")
        || after.starts_with("final")
        || after.starts_with("->")
        || after.starts_with(':')
        || after.starts_with('=');
    if !looks_like_fn {
        return None;
    }
    let is_def = after.contains('{') || (!after.ends_with(';') && !after.contains("= 0"));
    let sig = code.split('{').next().unwrap_or(code).trim().trim_end_matches(';').to_string();
    Some((name.to_string(), is_def, sig))
}

fn parse_include_target(s: &str) -> Option<(String, bool)> {
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some((rest[..end].to_string(), false));
    }
    if let Some(rest) = s.strip_prefix('<') {
        let end = rest.find('>')?;
        return Some((rest[..end].to_string(), true));
    }
    None
}

fn resolve_include(file_dir: &str, header: &str, include_dirs: &[String], root: &str) -> Option<String> {
    let local = normalize(&slashes(&join(file_dir, header)));
    if is_file(&local) {
        return Some(local);
    }
    for d in include_dirs {
        let cand = normalize(&slashes(&join(d, header)));
        if is_file(&cand) {
            return Some(cand);
        }
    }
    let from_root = normalize(&slashes(&join(root, header)));
    if is_file(&from_root) {
        return Some(from_root);
    }
    None
}

fn count_braces(s: &str) -> (usize, usize) {
    let b = s.as_bytes();
    let mut in_str = false;
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' && (i == 0 || b[i - 1] != b'\\') {
            in_str = !in_str;
        } else if !in_str {
            if b[i] == b'{' {
                opens += 1;
            } else if b[i] == b'}' {
                closes += 1;
            }
        }
        i += 1;
    }
    (opens, closes)
}

fn scan_ident_refs(file: &str, text: &str, ident: &str, out: &mut Vec<(String, usize, usize, usize)>) {
    let ib = ident.as_bytes();
    let ilen = ib.len();
    let mut in_block = false;
    for (line_idx, raw) in text.lines().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let b = line.as_bytes();
        let mut i = 0;
        let mut in_str = false;
        while i < b.len() {
            if in_block {
                if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                    in_block = false;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_str {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 2;
                    continue;
                }
                if b[i] == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
                break;
            }
            if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
                in_block = true;
                i += 2;
                continue;
            }
            if b[i] == b'"' {
                in_str = true;
                i += 1;
                continue;
            }
            if i + ilen <= b.len() && &b[i..i + ilen] == ib {
                let left_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
                let right_ok =
                    i + ilen == b.len() || !(b[i + ilen].is_ascii_alphanumeric() || b[i + ilen] == b'_');
                if left_ok && right_ok {
                    out.push((file.to_string(), line_idx, i, i + ilen));
                    i += ilen;
                    continue;
                }
            }
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_cpp_namespaces_classes_methods_docs_and_includes() {
        let src = r#"
#include "math.hpp"
#include <vector>

namespace engine {
/// Computes dot product of two 3D vectors.
struct Vec3 {
  float x, y, z;
  /// Returns squared length.
  float length_sq() const { return x * x + y * y + z * z; }
};

/// Adds two integers.
int add(int a, int b) {
  return a + b;
}
}
"#;
        let idx = index_cpp_text("/proj/src/vec.hpp", src, &[], "/proj");
        assert_eq!(idx.includes.len(), 2);
        assert_eq!(idx.includes[0].header, "math.hpp");
        assert!(!idx.includes[0].is_system);

        let vec3 = idx.symbols.iter().find(|s| s.name == "Vec3").expect("Vec3");
        assert_eq!(vec3.qualified, "engine::Vec3");
        assert_eq!(vec3.kind, SYM_STRUCT);
        assert!(vec3.doc.contains("dot product"));

        let lsq = idx.symbols.iter().find(|s| s.name == "length_sq").expect("length_sq");
        assert_eq!(lsq.qualified, "engine::Vec3::length_sq");
        assert_eq!(lsq.kind, SYM_METHOD);
        assert!(lsq.doc.contains("squared length"));

        let add = idx.symbols.iter().find(|s| s.name == "add").expect("add");
        assert_eq!(add.qualified, "engine::add");
        assert!(add.is_definition);
    }

    #[test]
    fn finds_references_skipping_comments_and_strings() {
        let src = "int add(int a, int b);\n// add in comment\nconst char* s = \"add\";\nint x = add(1, 2);\n";
        let mut refs = Vec::new();
        scan_ident_refs("/a.cpp", src, "add", &mut refs);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].1, 0);
        assert_eq!(refs[1].1, 3);
    }
}
