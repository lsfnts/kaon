//! Zero-dependency Polyglot LSP 3.18 Server + Single-Process Multi-Client Daemon.
//!
//! Serves BOTH C/C++/ObjC/Headers (replacing `clangd`) AND `kaon.build`:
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
//!
//! The server starts compilers that a project names, so over TCP it only serves clients that know its token: both sides
//! prove that before anything else, without sending it. The token is in a file that only the user can read, or in
//! `KAON_LSP_TOKEN`, which addresses other than those of this machine need. Editors get through with `--connect` or
//! `--daemon`. What is sent isn't encrypted: use a tunnel between machines, with the same port on both sides, as the
//! proofs are only good for the address that the client asked for.

use crate::cas::fnv1a_64;
use crate::cpp_index::{
    CppSymbol, CppWorkspaceIndex, Open, OpenFile, SEMANTIC_TOKEN_MODIFIERS, SEMANTIC_TOKEN_TYPES, SYM_CLASS,
    SYM_ENUM, SYM_FUNCTION, SYM_METHOD, SYM_NAMESPACE, SYM_STRUCT, Uses, compute_folding_ranges,
    compute_selection_ranges, is_ident_byte, path_key,
};
use crate::fmt::{format_cpp, format_source, is_cpp_file};
use crate::json;
use crate::json::Value as Json;
use crate::live::{CheckCmd, Stop};
use crate::parse::{self, Expr, ExprKind, Stmt};
use crate::util::{dirname, is_file, join, mkdir, normalize, slashes, which};
use crate::worker::{Client, Doc, Job, Latest, Out, Worker, send};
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    #[default]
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

fn floor_char_boundary(line: &str, byte: usize) -> usize {
    let mut b = byte.min(line.len());
    while !line.is_char_boundary(b) {
        b -= 1;
    }
    b
}

/// The column that a client uses for a byte of a line.
fn byte_offset_to_col(line: &str, byte: usize, enc: PositionEncoding) -> usize {
    let end = floor_char_boundary(line, byte);
    let col = match enc {
        PositionEncoding::Utf8 => end,
        PositionEncoding::Utf16 => line[..end].chars().map(char::len_utf16).sum(),
        PositionEncoding::Utf32 => line[..end].chars().count(),
    };
    // Some ranges go past the end of the line on purpose.
    col + byte.saturating_sub(line.len())
}

/// Converts byte columns to those of a client, reading each file that isn't open once.
pub struct Columns<'a> {
    enc: PositionEncoding,
    /// Text and where its lines start, or nothing if it is all ASCII and its columns are right already.
    files: HashMap<String, Option<(std::borrow::Cow<'a, str>, Vec<usize>)>>,
}

impl<'a> Columns<'a> {
    pub fn new(enc: PositionEncoding, open: &'a HashMap<String, String>) -> Self {
        let mut c = Self { enc, files: HashMap::new() };
        for (uri, text) in open {
            c.add(uri_to_path(uri), text.into());
        }
        c
    }

    fn add(&mut self, path: String, text: std::borrow::Cow<'a, str>) {
        let entry = (!text.is_ascii()).then(|| {
            let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
            (text, starts)
        });
        self.files.insert(path, entry);
    }

    pub fn col(&mut self, path: &str, line: usize, byte: usize) -> usize {
        if self.enc == PositionEncoding::Utf8 {
            return byte;
        }
        if !self.files.contains_key(path) {
            self.add(path.to_string(), std::fs::read_to_string(path).unwrap_or_default().into());
        }
        let Some((text, starts)) = &self.files[path] else { return byte };
        let Some(&start) = starts.get(line) else { return byte };
        byte_offset_to_col(text[start..].lines().next().unwrap_or_default(), byte, self.enc)
    }

    /// Converts all positions in a message. They are in the file `path`, unless an object around them names another.
    pub fn convert(&mut self, v: &mut Json, path: &str) {
        match v {
            Json::Array(a) => a.iter_mut().for_each(|x| self.convert(x, path)),
            Json::Object(m) => {
                let number = |m: &json::Map<String, Json>, k: &str| m.get(k).and_then(Json::as_u64);
                if let (Some(line), Some(byte)) = (number(m, "line"), number(m, "character")) {
                    m.insert("character".into(), Json::from(self.col(path, line as usize, byte as usize)));
                    return;
                }
                // The ranges of incoming calls are in the file of the caller.
                let named = m.get("uri").or_else(|| m.get("from").and_then(|f| f.get("uri")));
                let own = named.and_then(Json::as_str).map(uri_to_path);
                let path = own.as_deref().unwrap_or(path);
                for (k, x) in m.iter_mut() {
                    match x {
                        Json::Object(files) if k == "changes" => {
                            for (uri, edits) in files.iter_mut() {
                                self.convert(edits, &uri_to_path(uri));
                            }
                        }
                        _ => self.convert(x, path),
                    }
                }
            }
            _ => {}
        }
    }

    /// Semantic tokens are numbers in groups of five: lines and columns from the last token, a length, and two more.
    fn convert_tokens(&mut self, data: &mut [Json], path: &str) {
        let (mut line, mut byte, mut last_col) = (0, 0, 0);
        for t in data.chunks_exact_mut(5) {
            let n = |i: usize| t[i].as_u64().unwrap_or(0) as usize;
            let (down, right, len) = (n(0), n(1), n(2));
            if down > 0 {
                (line, byte, last_col) = (line + down, 0, 0);
            }
            byte += right;
            let col = self.col(path, line, byte);
            let end = self.col(path, line, byte + len);
            t[1] = Json::from(col - last_col);
            t[2] = Json::from(end - col);
            last_col = col;
        }
    }
}

fn col_to_byte_offset(line: &str, col: usize, enc: PositionEncoding) -> usize {
    match enc {
        PositionEncoding::Utf8 => floor_char_boundary(line, col),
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
    /// What the last check of a file found out, and clang-tidy, with the text that it's about.
    pub latest: HashMap<String, Arc<Latest>>,
    pub tidy: HashMap<String, (Arc<str>, crate::clang_sema::TidyReport)>,
    /// Workspaces that are being read.
    indexing: HashSet<String>,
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
            latest: HashMap::new(),
            tidy: HashMap::new(),
            indexing: HashSet::new(),
        }
    }
}

/// For checks in the background.
impl SharedHub {
    /// Adds a workspace that will be read. Returns its folder, or nothing if it's there already.
    pub fn begin_index(&mut self, root: &str) -> Option<String> {
        let root = normalize(&slashes(root));
        if root.is_empty() || self.workspaces.contains_key(&root) {
            return None;
        }
        self.workspaces.insert(root.clone(), CppWorkspaceIndex::new(&root));
        self.indexing.insert(root.clone());
        Some(root)
    }

    pub fn end_index(&mut self, root: String, mut ws: CppWorkspaceIndex) {
        // What was opened in the meantime is newer than what is on disk.
        for (file, fi) in self.workspaces.remove(&root).unwrap_or_default().files {
            ws.put_file(file, fi);
        }
        self.indexing.remove(&root);
        self.workspaces.insert(root, ws);
    }

    pub fn is_indexing(&self, d: &Doc) -> bool {
        self.indexing.contains(&self.workspace_key_for(&uri_to_path(&d.uri), &d.roots))
    }

    pub fn known_diagnostics(&self, d: &Doc, open: &Open) -> Option<(String, Vec<Json>)> {
        self.diag_cache.get(&self.key(d, open)).cloned()
    }

    /// Looks at all headers of the file, so it isn't for free.
    pub fn key(&self, d: &Doc, open: &Open) -> (String, u64) {
        self.key_and_uses(d, open).0
    }

    /// The same with the open files that the file uses.
    pub fn key_and_uses(&self, d: &Doc, open: &Open) -> ((String, u64), Vec<String>) {
        self.diagnostics_key(&uri_to_path(&d.uri), &d.text, &d.roots, open)
    }

    pub fn job(&self, d: &Doc, open: &Open, edited: Vec<OpenFile>) -> Job {
        let path = uri_to_path(&d.uri);
        let ws = self.workspaces.get(&self.workspace_key_for(&path, &d.roots)).filter(|_| self.enable_compiler_diag);
        let clang = ws.and_then(|ws| crate::clang_sema::clang_cmd(ws, &path));
        Job {
            modules: ws.filter(|_| clang.is_some()).and_then(|ws| crate::ide_cli::module_plan(ws, &path, open)),
            clang,
            gcc: ws.and_then(|ws| syntax_cmd(&path, ws)).filter(|c| c.is_gcc),
            edited,
        }
    }

    /// Keeps the result of a check. Returns the diagnostics with their name.
    pub fn finish(&mut self, key: (String, u64), diags: Vec<Json>, latest: Option<Latest>) -> (String, Vec<Json>) {
        let id = format!("{:016x}", key.1);
        if self.diag_cache.len() > 1000 {
            self.diag_cache.clear();
        }
        if self.latest.len() > 100 {
            self.latest.clear();
        }
        if let Some(l) = latest {
            self.latest.insert(key.0.clone(), Arc::new(l));
        }
        self.diag_cache.insert(key, (id.clone(), diags.clone()));
        (id, diags)
    }

    pub fn tidy_report(&self, path: &str, text: &str) -> Option<&crate::clang_sema::TidyReport> {
        self.tidy.get(path).filter(|(of, _)| **of == *text).map(|(_, r)| r)
    }

    /// The types of what a file declares. With a worker, those that are known now.
    fn types(&self, live: bool, ws: &CppWorkspaceIndex, path: &str, text: &str) -> Option<crate::clang_sema::SemaInfo> {
        if live {
            return self.latest.get(path).map(|l| l.symbols_in(text));
        }
        crate::clang_sema::query_sema_ast(ws, path, text)
    }

    /// The definition of a macro, in the same way.
    fn macro_line(&self, live: bool, ws: &CppWorkspaceIndex, path: &str, text: &str, name: &str) -> Option<String> {
        if live {
            return self.latest.get(path)?.macros.defines.get(name).cloned();
        }
        crate::clang_sema::query_macros_and_branches(ws, path, text)?.defines.get(name).cloned()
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
        let norm_k = path_key(file_path);
        // Longest matching root wins.
        let mut best: Option<&str> = None;
        for r in client_roots.iter().map(String::as_str).chain(self.workspaces.keys().map(String::as_str)) {
            if r.is_empty() || !self.workspaces.contains_key(r) {
                continue;
            }
            let rk = path_key(r);
            let matches = norm_k == rk
                || (rk.ends_with('/') && norm_k.starts_with(&rk))
                || norm_k.strip_prefix(&rk).is_some_and(|rest| rest.starts_with('/'));
            if matches && best.is_none_or(|b| r.len() > b.len()) {
                best = Some(r);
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

    /// What the diagnostics of a file depend on: its text, and the headers and modules that it uses.
    fn diagnostics_key(&self, path: &str, text: &str, client_roots: &[String], open: &Open) -> ((String, u64), Vec<String>) {
        let ws = self.workspaces.get(&self.workspace_key_for(path, client_roots)).filter(|_| is_cpp_file(path));
        let uses = ws.map_or(Uses { stamp: 0, open: Vec::new() }, |ws| ws.uses(path, open));
        let mut key = format!("{:016x}{:016x}", fnv1a_64(text.as_bytes()), uses.stamp);
        // Until all is saved, it's Clang that says what is wrong.
        if uses.open.iter().any(|k| !open[k].is_saved()) && ws.and_then(|ws| syntax_cmd(path, ws)).is_some_and(|c| c.is_gcc) {
            key.push('-');
        }
        ((path.to_string(), fnv1a_64(key.as_bytes())), uses.open)
    }

    /// Diagnostics for the open files of a client that changed without an edit, as after one of a header.
    fn changed_diagnostics(&mut self, session: &ClientSession) -> Vec<Json> {
        let mut out = Vec::new();
        for (uri, text) in &session.docs {
            let path = uri_to_path(uri);
            let key = || self.diagnostics_key(&path, text, &session.roots, &Open::new()).0;
            if is_cpp_file(&path) && !self.diag_cache.contains_key(&key()) {
                let (_, diags) = self.diagnostics_for(uri, text, &session.roots);
                out.push(json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {"uri": uri, "diagnostics": diags}
                }));
            }
        }
        out
    }

    /// Computes or returns cached `(result_id, diagnostics)` for a file + buffer.
    pub fn diagnostics_for(&mut self, uri: &str, text: &str, client_roots: &[String]) -> (String, Vec<Json>) {
        let path = uri_to_path(uri);
        let (cache_key, _) = self.diagnostics_key(&path, text, client_roots, &Open::new());
        let h = cache_key.1;
        if self.diag_cache.len() > 1000 {
            self.diag_cache.clear();
        }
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
    /// The C++ files among them, for the worker.
    open: Open,
    pub roots: Vec<String>,
    pub encoding: PositionEncoding,
    pub shutdown: bool,
    pub cancelled: HashSet<String>,
    /// Checks files in the background. Without one, each message is answered when all is done.
    pub worker: Option<Worker>,
    pub client: Client,
}

impl ClientSession {
    fn doc(&self, uri: &str, text: &str) -> Doc {
        Doc { uri: uri.into(), text: text.into(), roots: self.roots.clone() }
    }

    fn open_roots(&self, hub: &Arc<RwLock<SharedHub>>, roots: &[String]) {
        for r in roots {
            match &self.worker {
                Some(w) => w.index(hub, r),
                None => hub.write().unwrap().ensure_workspace(r),
            }
        }
    }

    /// Takes the new text of a file, and gives its diagnostics unless the worker sends them later.
    fn changed(&mut self, hub: &Arc<RwLock<SharedHub>>, uri: &str, text: &str) -> Option<Json> {
        let path = uri_to_path(uri);
        let mut h = hub.write().unwrap();
        if is_cpp_file(&path) {
            h.update_file(&path, text, &self.roots);
            if let Some(w) = &self.worker {
                let doc = self.doc(uri, text);
                self.open.insert(path_key(&path), OpenFile::new(&path, &doc.text));
                w.changed(doc);
                return None;
            }
        }
        if self.worker.is_some() && self.client.pulls {
            return None;
        }
        let (_, diags) = h.diagnostics_for(uri, text, &self.roots);
        Some(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "diagnostics": diags}
        }))
    }
}

impl Default for ClientSession {
    fn default() -> Self {
        Self {
            docs: HashMap::new(),
            open: Open::new(),
            roots: Vec::new(),
            encoding: PositionEncoding::Utf16,
            shutdown: false,
            cancelled: HashSet::new(),
            worker: None,
            client: Client::default(),
        }
    }
}

pub fn uri_to_path(uri: &str) -> String {
    let raw = uri.strip_prefix("file:///").or_else(|| uri.strip_prefix("file://")).unwrap_or(uri);
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&b, after)) = rest.split_first() {
        let hex = after.get(..2).filter(|h| b == b'%' && h.iter().all(u8::is_ascii_hexdigit));
        match hex.and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(decoded) => {
                bytes.push(decoded);
                rest = &after[2..];
            }
            None => {
                bytes.push(b);
                rest = after;
            }
        }
    }
    let decoded = String::from_utf8_lossy(&bytes).into_owned();
    if cfg!(windows) {
        normalize(&slashes(&decoded))
    } else if decoded.starts_with('/') {
        normalize(&decoded)
    } else {
        normalize(&format!("/{decoded}"))
    }
}

pub fn path_to_uri(path: &str) -> String {
    let mut p = String::with_capacity(path.len());
    for b in slashes(path).bytes() {
        if b.is_ascii_alphanumeric() || b"/:-._~+@,()!$&'*;=".contains(&b) {
            p.push(b as char);
        } else {
            p.push_str(&format!("%{b:02X}"));
        }
    }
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

pub fn write_lsp_message<W: Write>(writer: &mut W, msg: &Json) {
    let body = msg.to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body);
    let _ = writer.flush();
}

// ---------------------------------------------------------------------------
// Live C/C++ Compiler Diagnostics (`clang++` / `clang -fsyntax-only`)
// ---------------------------------------------------------------------------

pub fn run_cpp_diagnostics(file_path: &str, text: &str, cpp: &CppWorkspaceIndex) -> Vec<Json> {
    let mut diags = match check_syntax(file_path, text, cpp) {
        Ok(Some(d)) => d,
        // Without a compiler there is nothing to say about any file.
        Ok(None) => return Vec::new(),
        Err(e) => vec![json!({
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            "severity": 1,
            "source": "kaon-cpp",
            "message": e
        })],
    };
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

/// What the compiler says about `text`, or nothing if there is no compiler. That it couldn't check it is an error.
pub fn check_syntax(file_path: &str, text: &str, cpp: &CppWorkspaceIndex) -> Result<Option<Vec<Json>>, String> {
    check_syntax_with_overlay(file_path, text, cpp, &Open::new())
}

/// Same as [`check_syntax`], substituting any unsaved files in `open` via Clang's `-ivfsoverlay`
/// so callers never need to mutate files on disk.
pub fn check_syntax_with_overlay(
    file_path: &str,
    text: &str,
    cpp: &CppWorkspaceIndex,
    open: &Open,
) -> Result<Option<Vec<Json>>, String> {
    let Some(mut cmd) = syntax_cmd(file_path, cpp) else { return Ok(None) };
    let compiler = cmd.compiler.clone();
    let stop = Stop::default();
    if !cmd.is_gcc && let Some(p) = crate::ide_cli::module_plan(cpp, file_path, open) {
        cmd.add_modules(&p.build(None, &stop));
    }
    let files: Vec<OpenFile> = open.values().cloned().collect();
    let ov = if !cmd.is_gcc && !files.is_empty() {
        crate::live::overlay(&files)
    } else {
        None
    };
    if let Some(ref o) = ov {
        cmd.add_copies(o);
    }
    let said = crate::live::messages(&cmd, text, &stop, false).map_err(|e| format!("can't run {compiler}: {e}"))?;
    let (success, stderr) = said.unwrap_or_default();
    let diags = parse_compiler_diagnostics(&stderr);
    if !success && !diags.iter().any(|d| d["severity"].as_u64() == Some(1)) {
        // An error in a header, or in how the compiler was called.
        let line = stderr.lines().find(|l| l.contains("error")).or(stderr.lines().next()).unwrap_or("no message");
        return Err(format!("{compiler} failed: {}", line.trim()));
    }
    Ok(Some(diags))
}

/// How to check a file with the compiler of the project, if there is one.
fn syntax_cmd(file_path: &str, cpp: &CppWorkspaceIndex) -> Option<CheckCmd> {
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
    let name_of = |c: &str| {
        let name = slashes(c).rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
        name.strip_suffix(".exe").map(String::from).unwrap_or(name)
    };
    // Those with the options of MSVC don't take the ones here.
    let compiler = if let Some(entry) = cc.filter(|e| !matches!(name_of(&e.compiler).as_str(), "cl" | "clang-cl")) {
        entry.compiler.clone()
    } else if is_c {
        if let Some(ref c) = tc.clang {
            c.clone()
        } else if which("gcc").is_some() {
            "gcc".into()
        } else {
            return None;
        }
    } else if let Some(ref cpp_bin) = tc.clang_pp {
        cpp_bin.clone()
    } else if which("g++").is_some() {
        "g++".into()
    } else {
        return None;
    };
    let is_clang = name_of(&compiler).contains("clang");
    let is_gcc = !is_clang && ["gcc", "g++"].iter().any(|n| name_of(&compiler).contains(n));

    let mut args = Vec::new();
    let mut cwd = String::new();
    let file_dir = dirname(file_path);
    if !file_dir.is_empty() {
        args.push(format!("-I{file_dir}"));
    }

    if let Some(entry) = cc {
        for a in &entry.args {
            if !a.ends_with(".c") && !a.ends_with(".cpp") && !a.ends_with(".cc") && !a.ends_with(".cxx") {
                args.push(a.clone());
            }
        }
        if !is_c && entry.std_flag.is_none() {
            args.push("-std=c++23".into());
        }
        if !entry.directory.is_empty() && std::path::Path::new(&entry.directory).is_dir() {
            cwd = entry.directory.clone();
        }
    } else if !is_c {
        args.push("-std=c++23".into());
    }
    Some(CheckCmd { compiler, is_gcc, args, cwd, lang: lang_flag, ..Default::default() })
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
    let is_w = is_ident_byte;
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
    let prefix = &l[..floor_char_boundary(l, ch)];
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
    while start > 0 && is_ident_byte(eb[start - 1]) {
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

/// Answers a message. Inside, columns are bytes: those of the client are converted here, on the way in and out.
pub fn handle_message(
    msg: &Json,
    session: &mut ClientSession,
    hub: &Arc<RwLock<SharedHub>>,
) -> Vec<Json> {
    let method = msg["method"].as_str().unwrap_or_default();
    let params = &msg["params"];
    let uri = [&params["textDocument"]["uri"], &params["item"]["uri"], &params["uri"]].into_iter().find_map(Json::as_str);
    let uri = uri.unwrap_or_default().to_string();

    let mut converted = None;
    if ["position", "range", "positions"].iter().any(|k| !params[*k].is_null())
        && let Some(text) = session.docs.get(&uri)
    {
        let enc = session.encoding;
        let fix = |p: &mut Json| {
            let (Some(line), Some(col)) = (p["line"].as_u64(), p["character"].as_u64()) else { return };
            if let Some(l) = text.lines().nth(line as usize) {
                p["character"] = Json::from(col_to_byte_offset(l, col as usize, enc));
            }
        };
        let mut m = msg.clone();
        let p = &mut m["params"];
        if !p["position"].is_null() {
            fix(&mut p["position"]);
        }
        if !p["range"].is_null() {
            fix(&mut p["range"]["start"]);
            fix(&mut p["range"]["end"]);
        }
        p.get_mut("positions").and_then(Json::as_array_mut).into_iter().flatten().for_each(fix);
        converted = Some(m);
    }

    let mut out = handle_in_bytes(converted.as_ref().unwrap_or(msg), session, hub);
    if session.encoding != PositionEncoding::Utf8 {
        let mut columns = Columns::new(session.encoding, &session.docs);
        let path = uri_to_path(&uri);
        for m in &mut out {
            if method.starts_with("textDocument/semanticTokens/") {
                if let Some(data) = m.get_mut("result").and_then(|r| r.get_mut("data")).and_then(Json::as_array_mut) {
                    columns.convert_tokens(data, &path);
                }
            } else {
                columns.convert(m, &path);
            }
        }
    }
    out
}

fn handle_in_bytes(
    msg: &Json,
    session: &mut ClientSession,
    hub: &Arc<RwLock<SharedHub>>,
) -> Vec<Json> {
    let method = msg["method"].as_str().unwrap_or_default();
    let id = &msg["id"];
    let mut out = Vec::new();
    if msg["method"].is_null() {
        // The answer to a request from here.
        return out;
    }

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
            if let Some(w) = &session.worker {
                w.cancel(&msg["params"]["id"]);
            } else if !msg["params"]["id"].is_null() {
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
            let can = &msg["params"]["capabilities"];
            let refreshes = |what: &str| can["workspace"][what]["refreshSupport"].as_bool().unwrap_or(false);
            session.client = Client {
                encoding: session.encoding,
                pulls: !can["textDocument"]["diagnostic"].is_null(),
                refreshes_diagnostics: refreshes("diagnostics"),
                refreshes_hints: refreshes("inlayHint"),
                refreshes_tokens: refreshes("semanticTokens"),
            };
            if let Some(w) = &session.worker {
                w.client(session.client.clone());
            }
            session.open_roots(hub, &session.roots);

            let tok_types: Vec<Json> = SEMANTIC_TOKEN_TYPES.iter().map(|&s| Json::from(s)).collect();
            let tok_mods: Vec<Json> = SEMANTIC_TOKEN_MODIFIERS.iter().map(|&s| Json::from(s)).collect();

            out.push(json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "result": {
                    "capabilities": {
                        "positionEncoding": session.encoding.as_str(),
                        "textDocumentSync": {
                            // Files that an editor has open are as they are there, saved or not.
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
                for f in added {
                    if let Some(u) = f["uri"].as_str() {
                        let p = uri_to_path(u);
                        if !p.is_empty() && !session.roots.contains(&p) {
                            session.roots.push(p.clone());
                            session.open_roots(hub, &[p]);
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
                        // What is open here may have edits that the disk doesn't.
                        if is_cpp_file(&path) && !session.docs.contains_key(u) {
                            if let Ok(txt) = std::fs::read_to_string(&path) {
                                h.update_file(&path, &txt, &session.roots);
                            }
                        }
                    }
                }
                match &session.worker {
                    Some(w) => w.others_changed(),
                    None => out.extend(h.changed_diagnostics(session)),
                }
            }
        }
        "textDocument/didOpen" => {
            if let (Some(uri), Some(text)) = (
                msg["params"]["textDocument"]["uri"].as_str(),
                msg["params"]["textDocument"]["text"].as_str(),
            ) {
                session.docs.insert(uri.to_string(), text.to_string());
                out.extend(session.changed(hub, uri, text));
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
                    out.extend(session.changed(hub, uri, &current));
                    session.docs.insert(uri.to_string(), current);
                }
            }
        }
        "textDocument/didSave" => {
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                if let Some(t) = msg["params"]["text"].as_str() {
                    session.docs.insert(uri.to_string(), t.to_string());
                }
                if let Some(text) = session.docs.get(uri).cloned() {
                    out.extend(session.changed(hub, uri, &text));
                    // Other files may include this one.
                    match &session.worker {
                        Some(w) => w.others_changed(),
                        None => out.extend(hub.write().unwrap().changed_diagnostics(session)),
                    }
                }
            }
        }
        "textDocument/didClose" => {
            if let Some(uri) = msg["params"]["textDocument"]["uri"].as_str() {
                session.docs.remove(uri);
                let path = uri_to_path(uri);
                // What wasn't saved is gone.
                if session.open.remove(&path_key(&path)).is_some_and(|f| !f.is_saved())
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    hub.write().unwrap().update_file(&path, &text, &session.roots);
                }
                if let Some(w) = &session.worker {
                    w.closed(uri);
                }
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
            let known = if let Some(w) = session.worker.as_ref().filter(|_| is_cpp_file(&uri_to_path(uri))) {
                let doc = session.doc(uri, &text);
                let h = hub.read().unwrap();
                let Some(known) = h.known_diagnostics(&doc, &session.open).filter(|_| !h.is_indexing(&doc)) else {
                    w.pull(id, prev_id, doc);
                    return out;
                };
                known
            } else {
                hub.write().unwrap().diagnostics_for(uri, &text, &session.roots)
            };
            let (result_id, diags) = known;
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
                let (rid, diags) = if session.worker.is_some() && is_cpp_file(&uri_to_path(uri)) {
                    // The others are being checked.
                    let Some(known) = h.known_diagnostics(&session.doc(uri, text), &session.open) else { continue };
                    known
                } else {
                    h.diagnostics_for(uri, text, &session.roots)
                };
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
                            if let Some(sema) = h.types(session.worker.is_some(), ws, &path, text) {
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
                            if let Some(target) = imp
                                .resolved
                                .as_deref()
                                .or_else(|| ws.module_map.get(&imp.module_name).map(String::as_str))
                            {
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
        // Switch Source / Header (clangd compatible)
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
        // Switch Header Compilation Context
        "kaon/switchContext" => {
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
                    .get(&path_key(&path))
                    .map(|p| Json::from(path_to_uri(p)))
                    .unwrap_or(Json::Null);
                json!({"active": active, "contexts": contexts})
            } else {
                json!({"active": Json::Null, "contexts": []})
            };
            h.diag_cache.retain(|(p, _), _| p != &path);
            out.push(json!({"jsonrpc": "2.0", "id": id.clone(), "result": result}));
        }
        // Switch Active compile_commands.json Build Config
        "kaon/switchConfig" => {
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
                            let live = session.worker.is_some();
                            if let Some(def_line) = h.macro_line(live, ws, &path, t, &w) {
                                let macro_md = format!("```cpp\n{def_line}\n```\n\n*(Macro expansion from Clang)*");
                                md = Some(match md {
                                    Some(existing) => format!("{existing}\n\n{macro_md}"),
                                    None => macro_md,
                                });
                            }
                            if let Some(sema) = h.types(live, ws, &path, t) {
                                if let Some(ss) = sema.find_at(line, ch, &w) {
                                    let sema_md = crate::clang_sema::SemaInfo::format_hover(ss);
                                    md = Some(match md {
                                        Some(existing) => format!("{existing}\n\n{sema_md}"),
                                        None => sema_md,
                                    });
                                }
                            }
                            // Append live Clang ABI record layout (sizeof, alignof, cache lines, padding, packing savings) on struct/class hover.
                            let def_sym = ws.find_definitions(&w, &path).into_iter().next();
                            if def_sym.as_ref().is_some_and(|s| matches!(s.kind, 5 | 23)) {
                                let layouts = crate::clang_sema::query_record_layouts(ws, &path, t);
                                if let Some(lay) = layouts.iter().find(|l| l.name == w) {
                                    let lay_md = lay.format_hover();
                                    md = Some(match md {
                                        Some(existing) => format!("{existing}\n\n{lay_md}"),
                                        None => lay_md,
                                    });
                                }
                            }
                            // Append transitive call-graph effects (`allocates` / `throws` / `locks`) on function hover.
                            if def_sym.as_ref().is_some_and(|s| matches!(s.kind, 6 | 12)) {
                                let effects = ws.analyze_effects(&path);
                                if let Some(eff) = effects.iter().find(|e| e.name == w) {
                                    let mut tags = Vec::new();
                                    if eff.allocates { tags.push("allocates"); }
                                    if eff.throws { tags.push("throws"); }
                                    if eff.locks { tags.push("locks"); }
                                    let eff_md = if tags.is_empty() {
                                        "**Effects:** `pure / no-alloc / no-lock / no-throw`".to_string()
                                    } else if eff.via.is_empty() {
                                        format!("**Effects:** `{}`", tags.join("`, `"))
                                    } else {
                                        format!("**Effects:** `{}` *(via `{}`)*", tags.join("`, `"), eff.via.join("`, `"))
                                    };
                                    md = Some(match md {
                                        Some(existing) => format!("{existing}\n\n{eff_md}"),
                                        None => eff_md,
                                    });
                                }
                            }
                            // Append live LLVM SIMD vectorization / inlining remarks on the hovered line.
                            let remarks = crate::clang_sema::query_opt_remarks(ws, &path, t);
                            let line_remarks: Vec<String> = remarks
                                .into_iter()
                                .filter(|r| r.line == line)
                                .map(|r| format!("- `[{} · {}]` {}", r.pass, r.kind, r.message))
                                .collect();
                            if !line_remarks.is_empty() {
                                let rem_md = format!("**LLVM Remarks (`-O2`):**\n{}", line_remarks.join("\n"));
                                md = Some(match md {
                                    Some(existing) => format!("{existing}\n\n{rem_md}"),
                                    None => rem_md,
                                });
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
                                .and_then(|imp| {
                                    imp.resolved
                                        .as_deref()
                                        .or_else(|| ws.module_map.get(&imp.module_name).map(String::as_str))
                                })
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
                        if let Some(sema) = h.types(session.worker.is_some(), ws, &path, text) {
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
                    let sorts = crate::fmt::sorts_includes(&path);
                    let sorted = if sorts { format_cpp(t) } else { t.clone() };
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
                        let live = session.worker.is_some();
                        let types = || h.types(live, ws, &path, t).filter(|_| h.enable_compiler_diag);
                        for act in crate::refactor::collect_refactor_actions(ws, &path, t, sl, sc, el, ec, &types) {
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
                            if let Some((_, cached)) = h.known_diagnostics(&session.doc(uri, t), &session.open) {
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
                            let report = if let Some(w) = &session.worker {
                                let known = h.tidy_report(&path, t).cloned();
                                // It reads the file from the disk.
                                if known.is_none() && std::fs::read_to_string(&path).is_ok_and(|saved| saved == *t) {
                                    w.tidy(session.doc(uri, t));
                                }
                                known
                            } else {
                                crate::clang_sema::run_clang_tidy(ws, &path, None)
                            };
                            if let Some(report) = report {
                                let cur_key = path_key(&path);
                                for fix in report
                                    .fixes
                                    .into_iter()
                                    .filter(|f| f.file.is_empty() || path_key(&f.file) == cur_key)
                                    .take(12)
                                {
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
                    crate::fmt::format_cpp_for_file(&path, t)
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

fn serve_stream<R: BufRead>(reader: &mut R, writer: Box<dyn Write + Send>, hub: &Arc<RwLock<SharedHub>>) -> u8 {
    hub.read().unwrap().active_clients.fetch_add(1, Ordering::Relaxed);
    let out: Out = Arc::new(std::sync::Mutex::new(writer));
    let mut session = ClientSession { worker: Some(Worker::start(hub, &out)), ..Default::default() };
    let mut exit_code = 0u8;

    while let Some(raw) = read_lsp_message(reader) {
        let Ok(msg) = json::from_str::<Json>(&raw) else { continue };
        if msg["method"].as_str() == Some("exit") {
            exit_code = u8::from(!session.shutdown);
            break;
        }
        for resp in handle_message(&msg, &mut session, hub) {
            send(&out, &resp);
        }
    }

    hub.read().unwrap().active_clients.fetch_sub(1, Ordering::Relaxed);
    exit_code
}

const TOKEN_VARIABLE: &str = "KAON_LSP_TOKEN";
const GREETING: &str = "KAON-LSP-AUTH ";

/// 32 bytes that nobody can guess, in hexadecimal.
fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            // RtlGenRandom
            fn SystemFunction036(buffer: *mut u8, len: u32) -> u8;
        }
        if unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) } == 0 {
            return Err("kaon lsp: Windows gave no random numbers".into());
        }
    }
    #[cfg(not(windows))]
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("kaon lsp: can't read /dev/urandom: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The folder of the user for what the server and its clients share. Never one that others can write to.
pub fn user_dir() -> Result<String, String> {
    let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else {
        var("XDG_RUNTIME_DIR").or_else(|| var("XDG_CACHE_HOME")).or_else(|| var("HOME").map(|h| format!("{h}/.cache")))
    };
    let base = base.ok_or("kaon lsp: found no folder of the user for the token, so set KAON_LSP_TOKEN")?;
    let dir = format!("{}/kaon", slashes(&base));
    mkdir(&dir)?;
    Ok(dir)
}

/// The secret that the server and its clients have in common, made when it is first needed.
fn shared_token() -> Result<String, String> {
    if let Ok(t) = std::env::var(TOKEN_VARIABLE) {
        return if t.len() >= 16 { Ok(t) } else { Err(format!("kaon lsp: {TOKEN_VARIABLE} needs at least 16 characters")) };
    }
    token_in(&format!("{}/lsp-token", user_dir()?))
}

fn token_in(path: &str) -> Result<String, String> {
    let mut new = std::fs::OpenOptions::new();
    new.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
    match new.open(path) {
        Ok(mut f) => {
            let token = random_token()?;
            f.write_all(token.as_bytes()).map_err(|e| format!("kaon lsp: can't write {path}: {e}"))?;
            return Ok(token);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("kaon lsp: can't create {path}: {e}")),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(path).map_err(|e| format!("kaon lsp: {path}: {e}"))?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            return Err(format!("kaon lsp: others can read {path}. Delete it to get another token"));
        }
    }
    // Another process may be writing it right now.
    for _ in 0..40 {
        let token = std::fs::read_to_string(path).map_err(|e| format!("kaon lsp: can't read {path}: {e}"))?;
        if token.trim().len() == 64 {
            return Ok(token.trim().to_string());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("kaon lsp: {path} has no token. Delete it to get another one"))
}

/// Shows that one side knows the token, for two random numbers that are only used once, and for the server's address.
/// Without the address, a program at another one could pass the proofs on to the server, and then be in between.
fn proof(token: &str, side: &str, at: &str, client: &str, server: &str) -> String {
    crate::util::sha1(&format!("{token}\n{side}\n{at}\n{client}\n{server}\n{token}"))
}

/// The same for both sides, also if the server has an IPv6 socket for IPv4 addresses.
fn address(a: std::net::SocketAddr) -> String {
    format!("{} {}", a.ip().to_canonical(), a.port())
}

/// Compares without telling by the time it takes how much was right.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// Reads a short line and nothing after it. All of it has to come within 5 seconds, however slowly.
fn read_short_line(mut s: &TcpStream) -> std::io::Result<String> {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let mut line = Vec::new();
    let mut b = [0u8];
    while line.len() < 256 {
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        s.set_read_timeout(Some(left))?;
        s.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        line.push(b[0]);
    }
    Err(std::io::ErrorKind::InvalidData.into())
}

/// Whether a client knows the token. Only then what it sends is read as messages.
fn accept_client(mut s: &TcpStream, token: &str) -> Result<bool, String> {
    let fail = |e: std::io::Error| e.to_string();
    let hello = read_short_line(s).map_err(fail)?;
    let Some(client) = hello.strip_prefix(GREETING).filter(|c| c.len() == 64) else { return Ok(false) };
    let server = random_token()?;
    let at = address(s.local_addr().map_err(fail)?);
    s.write_all(format!("{server} {}\n", proof(token, "server", &at, client, &server)).as_bytes()).map_err(fail)?;
    let answer = read_short_line(s).map_err(fail)?;
    s.set_read_timeout(None).map_err(fail)?;
    Ok(same_secret(&answer, &proof(token, "client", &at, client, &server)))
}

/// Connects to a server, which has to know the token too: another program may have taken its port.
fn connect(addr: &str, token: &str) -> Result<TcpStream, String> {
    let fail = |e: std::io::Error| format!("kaon lsp: cannot connect to `{addr}`: {e}");
    let mut s = match addr.parse() {
        Ok(a) => TcpStream::connect_timeout(&a, Duration::from_secs(5)),
        Err(_) => TcpStream::connect(addr),
    }
    .map_err(fail)?;
    let client = random_token()?;
    s.write_all(format!("{GREETING}{client}\n").as_bytes()).map_err(fail)?;
    let answer = read_short_line(&s).map_err(fail)?;
    let (server, theirs) = answer.split_once(' ').unwrap_or_default();
    let at = address(s.peer_addr().map_err(fail)?);
    if !same_secret(theirs, &proof(token, "server", &at, &client, server)) {
        return Err(format!(
            "kaon lsp: what listens on `{addr}` doesn't have the token of this user, or is at another address (a tunnel \
             needs the same port on both sides)"
        ));
    }
    s.write_all(format!("{}\n", proof(token, "client", &at, &client, server)).as_bytes()).map_err(fail)?;
    s.set_read_timeout(None).map_err(fail)?;
    Ok(s)
}

/// Runs ONE resident Kaon LSP process accepting ANY number of concurrent TCP clients, if they know the token.
/// Its address is written to `addr_file`.
pub fn run_lsp_tcp_server(bind_addr: &str, addr_file: Option<&str>) -> Result<u8, String> {
    let mut addrs = std::net::ToSocketAddrs::to_socket_addrs(bind_addr)
        .map_err(|e| format!("kaon lsp: cannot bind `{bind_addr}`: {e}"))?;
    if !addrs.all(|a| a.ip().is_loopback()) && std::env::var(TOKEN_VARIABLE).is_err() {
        return Err(format!("kaon lsp: other machines can reach `{bind_addr}`, so set {TOKEN_VARIABLE} here and for them"));
    }
    let token = Arc::new(shared_token()?);
    let listener = TcpListener::bind(bind_addr)
        .map_err(|e| format!("kaon lsp: cannot bind `{bind_addr}`: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("kaon lsp: local_addr failed: {e}"))?;
    if let Some(f) = addr_file {
        std::fs::write(f, local_addr.to_string()).map_err(|e| format!("kaon lsp: can't write {f}: {e}"))?;
    }
    eprintln!("KAON_LSP_LISTEN={local_addr}");

    let hub = Arc::new(RwLock::new(SharedHub::default()));
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else { continue };
        let hub_clone = Arc::clone(&hub);
        let token = Arc::clone(&token);
        std::thread::spawn(move || {
            if !accept_client(&stream, &token).unwrap_or(false) {
                return;
            }
            let Ok(read_stream) = stream.try_clone() else { return };
            let mut reader = BufReader::new(read_stream);
            serve_stream(&mut reader, Box::new(stream), &hub_clone);
        });
    }
    Ok(0)
}

/// Bidirectional stdio <-> TCP proxy attaching a stdio editor to a running multi-client daemon.
pub fn run_lsp_proxy(stream: TcpStream) -> Result<u8, String> {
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


/// Auto-attaches stdio to the local shared Kaon LSP daemon (spawning it if not already running).
pub fn run_lsp_daemon(explicit_port: Option<u16>) -> Result<u8, String> {
    let token = shared_token()?;
    let dir = user_dir()?;
    // Where the last one listens. One for a port that was asked for has a file of its own.
    let addr_file = match explicit_port {
        Some(p) => format!("{dir}/lsp-daemon-{p}.addr"),
        None => format!("{dir}/lsp-daemon.addr"),
    };
    let running = || {
        let addr = std::fs::read_to_string(&addr_file).ok()?;
        connect(addr.trim(), &token).ok()
    };
    if let Some(s) = running() {
        return run_lsp_proxy(s);
    }

    let mut target_addr = format!("127.0.0.1:{}", explicit_port.unwrap_or(47391));
    if TcpListener::bind(&target_addr).is_err() {
        // Taken: by a server started with --listen, or by something else, which this must not talk to.
        match connect(&target_addr, &token) {
            Ok(s) => return run_lsp_proxy(s),
            Err(e) if explicit_port.is_some() => return Err(e),
            Err(_) => target_addr = "127.0.0.1:0".into(),
        }
    }

    // Spawn a single background Kaon LSP daemon listening on `target_addr`.
    let _ = std::fs::remove_file(&addr_file);
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
            fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
        }
        // It would get the pipes of the editor too, which then never close. (Input, output, and errors; not inherited.)
        for which in [-10i32, -11, -12] {
            unsafe { SetHandleInformation(GetStdHandle(which as u32), 1, 0) };
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut child = Command::new(exe)
        .args(["lsp", "--listen", &target_addr, "--addr-file", &addr_file])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn kaon lsp daemon: {e}"))?;

    for _ in 0..200 {
        if let Some(s) = running() {
            return run_lsp_proxy(s);
        }
        // One that was started at the same time may have been faster.
        if child.try_wait().is_ok_and(|s| s.is_some()) && let Ok(s) = connect(&target_addr, &token) {
            return run_lsp_proxy(s);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("kaon lsp daemon did not start on {target_addr}"))
}

/// Entrypoint for `kaon lsp [--listen ADDR | --connect ADDR | --daemon [--port PORT]]`.
pub fn run_lsp_cmd(args: &[String]) -> Result<u8, String> {
    let mut listen: Option<String> = None;
    let mut server: Option<String> = None;
    let mut addr_file: Option<String> = None;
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
            server = Some(args.get(i).ok_or("lsp: --connect needs host:port")?.clone());
        } else if let Some(v) = a.strip_prefix("--connect=") {
            server = Some(v.to_string());
        } else if a == "--addr-file" {
            i += 1;
            addr_file = Some(args.get(i).ok_or("lsp: --addr-file needs a path")?.clone());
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
        return run_lsp_tcp_server(&addr, addr_file.as_deref());
    }
    if let Some(addr) = server {
        return run_lsp_proxy(connect(&addr, &shared_token()?)?);
    }
    if daemon {
        return run_lsp_daemon(port);
    }

    // Default: single-client stdio
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let hub = Arc::new(RwLock::new(SharedHub::default()));
    let code = serve_stream(&mut reader, Box::new(std::io::stdout()), &hub);
    crate::live::forget_headers();
    Ok(code)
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

    fn open(session: &mut ClientSession, hub: &Arc<RwLock<SharedHub>>, uri: &str, text: &str) -> Vec<Json> {
        let doc = json!({"uri": uri, "text": text});
        handle_message(&json!({"method": "textDocument/didOpen", "params": {"textDocument": doc}}), session, hub)
    }

    #[test]
    fn columns_are_those_of_the_client() {
        let hub = new_test_hub();
        let uri = "file:///columns/a.cpp";
        let ask = |enc: &str, method: &str, col: usize| {
            let mut c = ClientSession::default();
            handle_message(
                &json!({"id": 1, "method": "initialize", "params": {"capabilities": {"general": {"positionEncodings": [enc]}}}}),
                &mut c,
                &hub,
            );
            open(&mut c, &hub, uri, "void log(const char* s, int size);\nint size;\nint main() { log(\"é😀\", size + 7); }\n");
            let m = json!({"id": 2, "method": format!("textDocument/{method}"), "params": {
                "textDocument": {"uri": uri}, "position": {"line": 2, "character": col}, "newName": "n"
            }});
            handle_message(&m, &mut c, &hub)[0]["result"].clone()
        };
        // `size` in the third line, after characters of 1 and 2 units, or 2 and 4 bytes.
        for (enc, col) in [("utf-16", 24), ("utf-32", 23), ("utf-8", 27)] {
            let range = ask(enc, "prepareRename", col)["range"].clone();
            assert_eq!((range["start"]["character"].as_u64(), range["end"]["character"].as_u64()), (Some(col as u64), Some(col as u64 + 4)), "{enc}");
            let edits = ask(enc, "rename", col)["changes"].as_object().unwrap().values().next().unwrap().clone();
            let there = |e: &&Json| e["range"]["start"]["line"] == 2u64;
            assert_eq!(edits.as_array().unwrap().iter().find(there).unwrap()["range"], range, "{enc}");
            let tokens = ask(enc, "semanticTokens/full", 0)["data"].clone();
            let (mut line, mut at, mut found) = (0, 0, false);
            for t in tokens.as_array().unwrap().chunks(5) {
                let n = |i: usize| t[i].as_u64().unwrap();
                (line, at) = if n(0) > 0 { (line + n(0), n(1)) } else { (line, at + n(1)) };
                found |= (line, at, n(2)) == (2, col as u64 + 7, 1);
            }
            assert!(found, "the number, in {enc}: {tokens}");
        }
        // No column makes it stop, not even one inside of a character.
        for col in 0..40 {
            for enc in ["utf-8", "utf-16", "utf-32"] {
                ask(enc, "signatureHelp", col);
            }
        }
    }

    #[test]
    fn uris_with_other_characters() {
        let path = if cfg!(windows) { "C:/año/a b#1%.cpp" } else { "/año/a b#1%.cpp" };
        let uri = path_to_uri(path);
        assert!(uri.ends_with("/a%C3%B1o/a%20b%231%25.cpp"), "{uri}");
        assert_eq!(uri_to_path(&uri), path);
    }

    #[test]
    fn errors_go_away_with_their_cause_in_a_header() {
        if crate::clang_sema::ClangToolchain::discover().clang_pp.is_none() {
            return;
        }
        let dir = normalize(&slashes(&std::env::temp_dir().join(format!("kaon_lsp_{}", std::process::id())).to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (header, source) = (format!("{dir}/a.h"), format!("{dir}/a.cpp"));
        let text = "#include \"a.h\"\nint main() { return f(); }\n";
        std::fs::write(&header, "int g();\n").unwrap();
        std::fs::write(&source, text).unwrap();
        let hub = Arc::new(RwLock::new(SharedHub::default()));
        let mut c = ClientSession::default();
        handle_message(&json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&dir)}}), &mut c, &hub);
        let errors = |m: &Json| {
            m["params"]["diagnostics"].as_array().unwrap().iter().filter(|d| d["severity"] == 1u64).count()
        };
        assert_eq!(errors(&open(&mut c, &hub, &path_to_uri(&source), text)[0]), 1);

        let fixed = "int g();\nint f();\n";
        open(&mut c, &hub, &path_to_uri(&header), "int g();\n");
        std::fs::write(&header, fixed).unwrap();
        let save = json!({"textDocument": {"uri": path_to_uri(&header)}, "text": fixed});
        let out = handle_message(&json!({"method": "textDocument/didSave", "params": save}), &mut c, &hub);
        let of_source = out.iter().find(|m| m["params"]["uri"].as_str() == Some(path_to_uri(&source).as_str()));
        assert_eq!(errors(of_source.expect("the source is checked again")), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client of a real server.
    struct Editor {
        stream: TcpStream,
        incoming: std::sync::mpsc::Receiver<Json>,
        id: u64,
    }

    impl Editor {
        fn new(dir: &str, capabilities: Json) -> Editor {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            std::thread::spawn(move || {
                let s = l.accept().unwrap().0;
                let hub = Arc::new(RwLock::new(SharedHub::default()));
                serve_stream(&mut BufReader::new(s.try_clone().unwrap()), Box::new(s), &hub)
            });
            let stream = TcpStream::connect(addr).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (tx, incoming) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                while let Some(m) = read_lsp_message(&mut reader) {
                    let _ = tx.send(json::from_str(&m).unwrap());
                }
            });
            let mut e = Editor { stream, incoming, id: 0 };
            e.ask("initialize", json!({"rootUri": path_to_uri(dir), "capabilities": capabilities}));
            e
        }

        fn tell(&mut self, method: &str, params: Json) {
            write_lsp_message(&mut self.stream, &json!({"jsonrpc": "2.0", "method": method, "params": params}));
        }

        fn request(&mut self, method: &str, params: Json) -> u64 {
            self.id += 1;
            write_lsp_message(&mut self.stream, &json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}));
            self.id
        }

        fn wait(&mut self, what: &str, is_it: impl Fn(&Json) -> bool) -> Json {
            loop {
                let m = self.incoming.recv_timeout(Duration::from_secs(40)).unwrap_or_else(|_| panic!("no {what}"));
                if is_it(&m) {
                    return m;
                }
            }
        }

        fn ask(&mut self, method: &str, params: Json) -> Json {
            let id = self.request(method, params);
            self.wait(method, |m| m["id"].as_u64() == Some(id))["result"].clone()
        }

        fn open(&mut self, uri: &str, text: &str) {
            self.tell("textDocument/didOpen", json!({"textDocument": {"uri": uri, "text": text}}));
        }

        fn edit(&mut self, uri: &str, text: &str) {
            self.tell("textDocument/didChange", json!({"textDocument": {"uri": uri}, "contentChanges": [{"text": text}]}));
        }
    }

    /// Lines with errors.
    fn errors_in(items: &Json) -> Vec<u64> {
        let of = |d: &&Json| d["severity"] == 1u64;
        items.as_array().unwrap().iter().filter(of).map(|d| d["range"]["start"]["line"].as_u64().unwrap()).collect()
    }

    fn live_project(name: &str) -> Option<String> {
        crate::clang_sema::ClangToolchain::discover().clang_pp.as_ref()?;
        let dir = std::env::temp_dir().join(format!("kaon_{name}_{}", std::process::id()));
        let dir = normalize(&slashes(&dir.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(format!("{dir}/a.h"), "#pragma once\n#include <vector>\nstruct A { int n; };\nA make();\n").unwrap();
        Some(dir)
    }

    #[test]
    fn checks_in_the_background() {
        let Some(dir) = live_project("live") else { return };
        let mut e = Editor::new(&dir, json!({"workspace": {"inlayHint": {"refreshSupport": true}}}));
        let uri = path_to_uri(&format!("{dir}/a.cpp"));
        let text = |body: &str| format!("#include \"a.h\"\n{body}int main() {{\n  auto a = make();\n  return a.n;\n}}\n");
        let sent = |m: &Json| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"].as_str() == Some(&uri);
        e.open(&uri, &text(""));
        assert_eq!(errors_in(&e.wait("first check", sent)["params"]["diagnostics"]), [0u64; 0]);
        e.wait("refresh", |m| m["method"] == "workspace/inlayHint/refresh");

        let at = |line: usize| json!({"textDocument": {"uri": uri.as_str()}, "position": {"line": line, "character": 7}});
        let hints = json!({"textDocument": {"uri": uri.as_str()}, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 99, "character": 0}}});
        let places = |h: &Json| -> Vec<(u64, String)> {
            let one = |i: &Json| (i["position"]["line"].as_u64().unwrap(), i["label"].as_str().unwrap().to_string());
            h.as_array().unwrap().iter().map(one).collect()
        };
        assert_eq!(places(&e.ask("textDocument/inlayHint", hints.clone())), [(2, ": A".to_string())]);

        // After many edits only the last one is checked. In the meantime, what is known has moved with the lines.
        for i in 0..20 {
            e.edit(&uri, &text(&format!("int x{i} = nope;\n")));
        }
        assert_eq!(places(&e.ask("textDocument/inlayHint", hints)), [(3, ": A".to_string())]);
        let hover = e.ask("textDocument/hover", at(3))["contents"]["value"].as_str().unwrap().to_string();
        assert!(hover.contains("Clang Sema"), "{hover}");
        let mut checks = 0;
        loop {
            let m = e.wait("the last text", sent);
            checks += 1;
            if errors_in(&m["params"]["diagnostics"]) == [1] {
                break;
            }
        }
        assert!(checks <= 2, "{checks} checks");
        // Undone, it's known already.
        e.edit(&uri, &text(""));
        assert!(errors_in(&e.wait("the first text", sent)["params"]["diagnostics"]).is_empty());

        // A header that changed counts for what includes it.
        let header = format!("{dir}/a.h");
        std::fs::write(&header, "#pragma once\nstruct A { int m; };\nA make();\n").unwrap();
        e.tell("workspace/didChangeWatchedFiles", json!({"changes": [{"uri": path_to_uri(&header), "type": 2}]}));
        assert_eq!(errors_in(&e.wait("check after the header", sent)["params"]["diagnostics"]), [3]);
        // One in the header itself is shown where it's included.
        std::fs::write(&header, "#pragma once\nstruct A { int n; };\nA make();\nint wrong = nope;\n").unwrap();
        e.tell("workspace/didChangeWatchedFiles", json!({"changes": [{"uri": path_to_uri(&header), "type": 2}]}));
        assert_eq!(errors_in(&e.wait("check of the header", sent)["params"]["diagnostics"]), [0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Waits for the diagnostics that a file has in the end.
    fn wait_for_errors(e: &mut Editor, uri: &str, lines: &[u64]) {
        let is_it = |m: &Json| {
            m["method"] == "textDocument/publishDiagnostics"
                && m["params"]["uri"].as_str() == Some(uri)
                && errors_in(&m["params"]["diagnostics"]) == lines
        };
        e.wait(&format!("errors in {lines:?} of {uri}"), is_it);
    }

    /// An edit of a header or a module counts for the files that use it before it's saved.
    #[test]
    fn edits_that_are_not_saved_count_for_others() {
        let Some(dir) = live_project("open") else { return };
        std::fs::write(format!("{dir}/m.cppm"), "export module m;\nexport int two() { return 2; }\n").unwrap();
        let mut e = Editor::new(&dir, json!({}));
        let uri = |f: &str| path_to_uri(&format!("{dir}/{f}"));
        let (a, b, header, module) = (uri("a.cpp"), uri("b.cpp"), uri("a.h"), uri("m.cppm"));
        let on_disk = |f: &str| std::fs::read_to_string(format!("{dir}/{f}")).unwrap();
        e.open(&a, "#include \"a.h\"\n\nint x = make().n;\n");
        wait_for_errors(&mut e, &a, &[]);
        e.open(&b, "#include \"a.h\"\nimport m;\nint x = make().n;\nint y = two();\n");
        wait_for_errors(&mut e, &b, &[]);
        e.open(&header, &on_disk("a.h"));
        wait_for_errors(&mut e, &header, &[]);

        let edited = "#pragma once\n#include <vector>\nstruct A { int m; };\nA make();\n";
        e.edit(&header, edited);
        wait_for_errors(&mut e, &header, &[]);
        // The order of the two isn't known.
        let mut left = vec![&a, &b];
        while !left.is_empty() {
            let m = e.wait("checks after the header", |m| m["method"] == "textDocument/publishDiagnostics");
            assert_eq!(errors_in(&m["params"]["diagnostics"]), [2], "{m}");
            left.retain(|u| m["params"]["uri"].as_str() != Some(u.as_str()));
        }
        // Saving it changes nothing for the others.
        std::fs::write(format!("{dir}/a.h"), edited).unwrap();
        e.tell("textDocument/didSave", json!({"textDocument": {"uri": header.as_str()}, "text": edited}));
        wait_for_errors(&mut e, &header, &[]);
        e.edit(&module, "");
        let m = e.wait("the module", |m| m["method"] == "textDocument/publishDiagnostics");
        assert_eq!(m["params"]["uri"].as_str(), Some(module.as_str()), "nothing else was checked");
        e.edit(&module, &on_disk("m.cppm"));
        e.edit(&header, "#pragma once\nstruct A { int n; };\nA make();\n");
        wait_for_errors(&mut e, &a, &[]);

        // The same with a module, and what isn't saved is gone when it's closed.
        e.edit(&module, "export module m;\nexport int three() { return 3; }\n");
        wait_for_errors(&mut e, &b, &[3]);
        e.tell("textDocument/didClose", json!({"textDocument": {"uri": module.as_str()}}));
        wait_for_errors(&mut e, &b, &[]);
        e.tell("textDocument/didClose", json!({"textDocument": {"uri": header.as_str()}}));
        wait_for_errors(&mut e, &a, &[2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A project that is built with GCC, which only knows what is saved.
    #[test]
    fn checks_with_gcc() {
        if which("g++").is_none() {
            return;
        }
        let Some(dir) = live_project("gcc") else { return };
        let entry = json!({"directory": dir.as_str(), "file": "a.cpp", "command": "g++ -std=c++20 -Wall -c a.cpp -o a.o"});
        std::fs::write(format!("{dir}/compile_commands.json"), json!([entry]).to_string()).unwrap();
        std::fs::write(format!("{dir}/a.cpp"), "").unwrap();
        let mut e = Editor::new(&dir, json!({}));
        let (a, header) = (path_to_uri(&format!("{dir}/a.cpp")), path_to_uri(&format!("{dir}/a.h")));
        let sent = |m: &Json| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"].as_str() == Some(&a);
        let said = |m: &Json| m["params"]["diagnostics"][0]["message"].as_str().unwrap_or_default().to_string();
        e.open(&a, "#include \"a.h\"\nint x = make().n + nope;\n");
        assert!(said(&e.wait("the check", sent)).contains("was not declared"), "GCC says it");
        let text = std::fs::read_to_string(format!("{dir}/a.h")).unwrap();
        e.open(&header, &text);
        wait_for_errors(&mut e, &header, &[]);
        let edited = text + "extern int nope;\nextern int nope2;\n";
        e.edit(&header, &edited);
        wait_for_errors(&mut e, &a, &[]);
        e.edit(&a, "#include \"a.h\"\nint x = make().n + nope3;\n");
        assert!(said(&e.wait("the check by Clang", sent)).contains("undeclared identifier"));
        std::fs::write(format!("{dir}/a.h"), &edited).unwrap();
        e.tell("textDocument/didSave", json!({"textDocument": {"uri": header.as_str()}, "text": edited.as_str()}));
        assert!(said(&e.wait("the check after it was saved", sent)).contains("was not declared"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answers_requests_for_diagnostics_when_they_are_known() {
        let Some(dir) = live_project("pull") else { return };
        let mut e = Editor::new(&dir, json!({"textDocument": {"diagnostic": {}}}));
        let uri = path_to_uri(&format!("{dir}/a.cpp"));
        e.open(&uri, "#include \"a.h\"\nint x = nope;\n");
        let of = |previous: Json| json!({"textDocument": {"uri": uri.as_str()}, "previousResultId": previous});
        let first = e.ask("textDocument/diagnostic", of(Json::Null));
        assert_eq!((first["kind"].as_str(), errors_in(&first["items"])), (Some("full"), vec![1]));
        assert_eq!(e.ask("textDocument/diagnostic", of(first["resultId"].clone()))["kind"], "unchanged");
        // Those that wait get the result of the last text, and one can be taken back.
        e.edit(&uri, "#include \"a.h\"\n\nint x = nope;\n");
        let (a, b) = (e.request("textDocument/diagnostic", of(Json::Null)), e.request("textDocument/diagnostic", of(Json::Null)));
        e.tell("$/cancelRequest", json!({"id": b}));
        e.edit(&uri, "#include \"a.h\"\n\n\nint x = nope;\n");
        let mut answers = HashMap::new();
        while answers.len() < 2 {
            let m = e.wait("answers", |_| true);
            assert_ne!(m["method"], "textDocument/publishDiagnostics", "it asks for them itself");
            if let Some(id) = m["id"].as_u64() {
                answers.insert(id, m);
            }
        }
        assert_eq!(answers[&b]["error"]["code"].as_i64(), Some(-32800));
        assert_eq!(errors_in(&answers[&a]["result"]["items"]), [3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_compiler_that_fails_is_an_error() {
        if crate::clang_sema::ClangToolchain::discover().clang_pp.is_none() {
            return;
        }
        // One in a header isn't in the file itself.
        let r = check_syntax("fails.cpp", "#include \"kaon-no-such.h\"\n", &CppWorkspaceIndex::default());
        assert!(r.unwrap().unwrap()[0]["message"].as_str().unwrap().contains("kaon-no-such.h"));
        let mut ws = CppWorkspaceIndex::default();
        let entry = |args: &[&str]| crate::cpp_index::CompileCmd {
            directory: String::new(),
            file: "fails.cpp".into(),
            compiler: "clang++".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            include_dirs: vec![],
            defines: vec![],
            std_flag: None,
        };
        ws.compile_db.insert("fails.cpp".into(), entry(&["-fdiagnostics-color=always"]));
        let r = check_syntax("fails.cpp", "int x = nope;\n", &ws).unwrap().unwrap();
        assert_eq!(r[0]["range"]["start"]["character"], 8u64);
        ws.compile_db.insert("fails.cpp".into(), entry(&["-fkaon-no-such-option"]));
        let e = check_syntax("fails.cpp", "int x;\n", &ws).unwrap_err();
        assert!(e.contains("kaon-no-such-option"), "{e}");
        assert_eq!(run_cpp_diagnostics("fails.cpp", "int x;\n", &ws)[0]["severity"], 1u64);
    }

    #[test]
    fn only_clients_with_the_token_get_in() {
        let token = random_token().unwrap();
        let serve = |token: &str| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let (addr, token) = (l.local_addr().unwrap().to_string(), token.to_string());
            (addr, std::thread::spawn(move || accept_client(&l.accept().unwrap().0, &token).unwrap_or(false)))
        };
        let (addr, server) = serve(&token);
        assert!(connect(&addr, &token).is_ok());
        assert!(server.join().unwrap());
        // Neither side goes on with one that has another token.
        let (addr, server) = serve(&token);
        assert!(connect(&addr, &random_token().unwrap()).is_err());
        assert!(!server.join().unwrap());
        // Nor is a message read from one without.
        let (addr, server) = serve(&token);
        TcpStream::connect(&addr).unwrap().write_all(b"Content-Length: 2\r\n\r\n{}").unwrap();
        assert!(!server.join().unwrap());
        // A client that guesses.
        let (addr, server) = serve(&token);
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(format!("{GREETING}{}\n{}\n", "0".repeat(64), "0".repeat(40)).as_bytes()).unwrap();
        assert!(!server.join().unwrap());
        // A program in between, which has no token, but passes on what the two say.
        let (addr, server) = serve(&token);
        let between = TcpListener::bind("127.0.0.1:0").unwrap();
        let its_addr = between.local_addr().unwrap().to_string();
        let relay = std::thread::spawn(move || {
            let (mut client, mut server) = (between.accept().unwrap().0, TcpStream::connect(&addr).unwrap());
            let hello = read_short_line(&client).unwrap();
            server.write_all(format!("{hello}\n").as_bytes()).unwrap();
            let answer = read_short_line(&server).unwrap();
            assert_eq!(answer.len(), 64 + 1 + 40);
            client.write_all(format!("{answer}\n").as_bytes()).unwrap();
            if let Ok(last) = read_short_line(&client) {
                server.write_all(format!("{last}\n").as_bytes()).unwrap();
            }
        });
        assert!(connect(&its_addr, &token).is_err());
        relay.join().unwrap();
        assert!(!server.join().unwrap());
    }

    #[test]
    fn the_token_is_made_once() {
        let file = slashes(&std::env::temp_dir().join(format!("kaon_token_{}", std::process::id())).to_string_lossy());
        let _ = std::fs::remove_file(&file);
        let all: Vec<String> = std::thread::scope(|s| {
            let all: Vec<_> = (0..8).map(|_| s.spawn(|| token_in(&file).unwrap())).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(all[0].len() == 64 && all.iter().all(|t| *t == all[0]), "{all:?}");
        let _ = std::fs::remove_file(&file);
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
