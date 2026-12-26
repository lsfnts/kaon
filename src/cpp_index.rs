//! Zero-dependency parallel C/C++/ObjC workspace symbol, include, type/call hierarchy,
//! semantic-token, inlay-hint, folding-range, and reference indexer.
//!
//! Powers BOTH Kaon's LSP 3.18 server (`src/lsp.rs`) and LSIF 0.6.0 index emitter (`src/lsif.rs`).

use crate::cas::{CompressionProfile, decode_kcas, encode_kcas_profile, khash64};
use crate::fmt::is_cpp_file;
use crate::json;
use crate::json::Value as Json;
use crate::util::{dirname, is_file, join, mkdir, normalize, slashes};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// LSP SymbolKind numeric codes.
pub const SYM_MODULE: i64 = 2;
pub const SYM_NAMESPACE: i64 = 3;
pub const SYM_CLASS: i64 = 5;
pub const SYM_METHOD: i64 = 6;
pub const SYM_ENUM: i64 = 10;
pub const SYM_INTERFACE: i64 = 11;
pub const SYM_FUNCTION: i64 = 12;
pub const SYM_CONSTANT: i64 = 14;
pub const SYM_STRUCT: i64 = 23;
pub const SYM_TYPE_PARAM: i64 = 26;

/// Semantic token type indices matching `SEMANTIC_TOKEN_TYPES` in `src/lsp.rs`.
pub const TOK_NAMESPACE: u32 = 0;
pub const TOK_TYPE: u32 = 1;
pub const TOK_CLASS: u32 = 2;
pub const TOK_ENUM: u32 = 3;
pub const TOK_STRUCT: u32 = 4;
pub const TOK_FUNCTION: u32 = 5;
pub const TOK_METHOD: u32 = 6;
pub const TOK_MACRO: u32 = 7;
pub const TOK_KEYWORD: u32 = 8;
pub const TOK_COMMENT: u32 = 9;
pub const TOK_STRING: u32 = 10;
pub const TOK_NUMBER: u32 = 11;

pub const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "namespace",
    "type",
    "class",
    "enum",
    "struct",
    "function",
    "method",
    "macro",
    "keyword",
    "comment",
    "string",
    "number",
];

pub const SEMANTIC_TOKEN_MODIFIERS: &[&str] = &["declaration", "definition", "readonly"];

#[derive(Clone, Debug)]
pub struct CppSymbol {
    pub name: String,
    pub qualified: String,
    pub kind: i64,
    pub file: String,
    pub line: usize, // 0-based
    pub col: usize,
    pub end_col: usize,
    pub body_end_line: usize,
    pub signature: String,
    pub doc: String,
    pub is_definition: bool,
    pub base_types: Vec<String>,
    pub params: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct IncludeRef {
    pub line: usize,
    pub header: String,
    pub is_system: bool,
    pub resolved: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ModuleImportRef {
    pub line: usize,
    pub module_name: String,
    pub is_export: bool,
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
    pub content_hash: u64,
    pub module_name: Option<String>,
    pub symbols: Vec<CppSymbol>,
    pub includes: Vec<IncludeRef>,
    pub module_imports: Vec<ModuleImportRef>,
}

#[derive(Clone, Debug)]
pub struct FoldingRange {
    pub start_line: usize,
    pub end_line: usize,
    pub kind: &'static str, // "comment" | "imports" | "region"
}

#[derive(Clone, Debug)]
pub struct InlayHintItem {
    pub line: usize,
    pub col: usize,
    pub label: String,
    pub kind: i64, // 1 = Type, 2 = Parameter
}

#[derive(Clone, Debug, Default)]
pub struct IndexStats {
    pub total_files: usize,
    pub reused_files: usize,
    pub reindexed_files: usize,
    pub total_symbols: usize,
    pub total_includes: usize,
    pub total_modules: usize,
    pub persisted_bytes: usize,
    pub index_path: String,
}

#[derive(Default)]
pub struct CppWorkspaceIndex {
    pub root: String,
    pub files: HashMap<String, FileIndex>,
    /// Fast lookup: unqualified symbol name -> list of `(file_path, symbol_index)`
    pub by_name: HashMap<String, Vec<(String, usize)>>,
    /// C++20/23 named module -> defining `.cppm`/`.ixx` file path.
    pub module_map: HashMap<String, String>,
    /// Header path -> list of TU files that `#include` it (for non-self-contained header compilation contexts).
    pub header_includers: HashMap<String, Vec<String>>,
    /// User/LSP-selected compilation context override per header (`header_key -> tu_path`).
    pub active_header_context: HashMap<String, String>,
    /// Discovered build configurations (`config_tag -> compile_commands.json path`).
    pub build_configs: BTreeMap<String, String>,
    /// Currently active build configuration tag (if multiple `compile_commands.json` exist).
    pub active_config: Option<String>,
    /// Per-file compile commands keyed by normalized path (lowercase on Windows).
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

    pub fn index_file_path(&self) -> String {
        join(&join(&self.root, ".kaon"), "index.kidx")
    }

    /// Loads `compile_commands.json` and warms/updates the workspace index (reusing persisted `.kaon/index.kidx`).
    pub fn index_workspace(&mut self) {
        let _ = self.index_workspace_resumable(false);
    }

    /// Resumable parallel workspace indexer: loads `.kaon/index.kidx` first, hashes files via `khash64`,
    /// reuses unchanged entries, re-indexes only modified/new files in parallel, and optionally persists.
    pub fn index_workspace_resumable(&mut self, persist: bool) -> IndexStats {
        let mut stats = IndexStats {
            index_path: self.index_file_path(),
            ..Default::default()
        };
        if self.root.is_empty() || !Path::new(&self.root).is_dir() {
            return stats;
        }
        self.load_compile_commands();
        let _ = self.load_persisted_index();

        let mut source_files = Vec::new();
        collect_cpp_files(&self.root, &mut source_files);
        source_files.sort();
        source_files.dedup();

        let existing_hashes: HashMap<String, u64> = self
            .files
            .iter()
            .map(|(k, v)| (k.clone(), v.content_hash))
            .collect();

        let mut to_index: Vec<(String, String, u64)> = Vec::new();
        let mut live_set: HashSet<String> = HashSet::with_capacity(source_files.len());
        for f in &source_files {
            live_set.insert(f.clone());
            let Ok(text) = fs::read_to_string(f) else { continue };
            let h = khash64(text.as_bytes());
            if existing_hashes.get(f).copied() == Some(h) && h != 0 {
                stats.reused_files += 1;
            } else {
                to_index.push((f.clone(), text, h));
            }
        }
        self.files.retain(|k, _| live_set.contains(k));
        stats.reindexed_files = to_index.len();

        let inc_dirs = &self.all_include_dirs;
        let root = &self.root;
        let threads = std::thread::available_parallelism()
            .map_or(4, |p| p.get())
            .min(to_index.len().max(1))
            .min(16);

        let mut results: Vec<(String, FileIndex)> = Vec::with_capacity(to_index.len());
        if to_index.len() <= 8 || threads <= 1 {
            for (f, text, h) in &to_index {
                let mut fi = index_cpp_text(f, text, inc_dirs, root);
                fi.content_hash = *h;
                results.push((f.clone(), fi));
            }
        } else {
            let chunk_size = (to_index.len() + threads - 1) / threads.max(1);
            let chunks: Vec<&[(String, String, u64)]> = to_index.chunks(chunk_size.max(1)).collect();
            let partial: Vec<Vec<(String, FileIndex)>> = std::thread::scope(|s| {
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|ch| {
                        s.spawn(move || {
                            let mut local = Vec::with_capacity(ch.len());
                            for (f, text, h) in ch {
                                let mut fi = index_cpp_text(f, text, inc_dirs, root);
                                fi.content_hash = *h;
                                local.push((f.clone(), fi));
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

        for (f, idx) in results {
            self.files.insert(f, idx);
        }
        self.rebuild_derived_maps();
        self.indexed = true;

        stats.total_files = self.files.len();
        stats.total_symbols = self.files.values().map(|f| f.symbols.len()).sum();
        stats.total_includes = self.files.values().map(|f| f.includes.len()).sum();
        stats.total_modules = self.module_map.len();
        if persist {
            if let Ok((_, sz)) = self.save_persisted_index() {
                stats.persisted_bytes = sz;
            }
        } else if let Ok(meta) = fs::metadata(&stats.index_path) {
            stats.persisted_bytes = meta.len() as usize;
        }
        stats
    }

    /// Rebuilds `by_name`, `module_map`, `header_includers`, and resolves `module_imports` across all indexed files.
    pub fn rebuild_derived_maps(&mut self) {
        self.by_name.clear();
        self.module_map.clear();
        self.header_includers.clear();

        for (file, fi) in &self.files {
            for (i, sym) in fi.symbols.iter().enumerate() {
                self.by_name.entry(sym.name.clone()).or_default().push((file.clone(), i));
            }
            if let Some(m) = &fi.module_name {
                self.module_map.insert(m.clone(), file.clone());
            }
            for inc in &fi.includes {
                if let Some(res) = &inc.resolved {
                    let list = self.header_includers.entry(path_key(res)).or_default();
                    if !list.contains(file) {
                        list.push(file.clone());
                    }
                }
            }
        }
        for list in self.header_includers.values_mut() {
            list.sort();
        }
        let mod_map = self.module_map.clone();
        for fi in self.files.values_mut() {
            let cur_mod = fi.module_name.as_deref().and_then(|m| m.split(':').next()).unwrap_or("");
            for imp in &mut fi.module_imports {
                let lookup = if let Some(part) = imp.module_name.strip_prefix(':') {
                    format!("{cur_mod}:{part}")
                } else {
                    imp.module_name.clone()
                };
                imp.resolved = mod_map.get(&lookup).cloned();
            }
        }
    }

    /// Persists the workspace index to `.kaon/index.kidx` compressed with KCAS v3 (`KAON-DEEP`).
    pub fn save_persisted_index(&self) -> Result<(String, usize), String> {
        let path = self.index_file_path();
        let parent = dirname(&path);
        if !parent.is_empty() {
            let _ = mkdir(parent);
        }
        let mut files_arr = Vec::with_capacity(self.files.len());
        for (file, fi) in &self.files {
            let syms: Vec<Json> = fi
                .symbols
                .iter()
                .map(|s| {
                    json!({
                        "n": s.name, "q": s.qualified, "k": s.kind, "l": s.line,
                        "c": s.col, "ec": s.end_col, "be": s.body_end_line,
                        "sig": s.signature, "doc": s.doc, "def": s.is_definition,
                        "bases": s.base_types, "params": s.params
                    })
                })
                .collect();
            let incs: Vec<Json> = fi
                .includes
                .iter()
                .map(|inc| {
                    json!({
                        "l": inc.line, "h": inc.header, "sys": inc.is_system,
                        "r": inc.resolved.clone().unwrap_or_default()
                    })
                })
                .collect();
            let imps: Vec<Json> = fi
                .module_imports
                .iter()
                .map(|m| json!({"l": m.line, "m": m.module_name, "e": m.is_export}))
                .collect();
            files_arr.push(json!({
                "f": file,
                "h": format!("{:016x}", fi.content_hash),
                "mod": fi.module_name.clone().unwrap_or_default(),
                "syms": syms,
                "incs": incs,
                "imps": imps
            }));
        }
        let payload = json!({"v": 1, "root": self.root, "files": files_arr}).to_string();
        let encoded = encode_kcas_profile(payload.as_bytes(), CompressionProfile::Deep);
        let tmp = format!("{path}.tmp.{}", std::process::id());
        fs::write(&tmp, &encoded).map_err(|e| format!("write {tmp}: {e}"))?;
        let _ = fs::rename(&tmp, &path);
        let _ = fs::remove_file(&tmp);
        Ok((path, encoded.len()))
    }

    /// Loads persisted `.kaon/index.kidx` into memory if present and valid.
    pub fn load_persisted_index(&mut self) -> Result<bool, String> {
        let path = self.index_file_path();
        let Ok(bytes) = fs::read(&path) else { return Ok(false) };
        let raw = decode_kcas(&bytes)?;
        let text = String::from_utf8(raw).map_err(|e| format!("utf8 index: {e}"))?;
        let val: Json = json::from_str(&text).map_err(|e| format!("parse index: {e}"))?;
        let Some(arr) = val["files"].as_array() else { return Ok(false) };
        self.files.clear();
        for item in arr {
            let Some(file) = item["f"].as_str() else { continue };
            let hash = item["h"].as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0);
            let module_name = item["mod"].as_str().filter(|s| !s.is_empty()).map(String::from);
            let mut symbols = Vec::new();
            if let Some(sa) = item["syms"].as_array() {
                for s in sa {
                    symbols.push(CppSymbol {
                        name: s["n"].as_str().unwrap_or_default().to_string(),
                        qualified: s["q"].as_str().unwrap_or_default().to_string(),
                        kind: s["k"].as_i64().unwrap_or(SYM_FUNCTION),
                        file: file.to_string(),
                        line: s["l"].as_u64().unwrap_or(0) as usize,
                        col: s["c"].as_u64().unwrap_or(0) as usize,
                        end_col: s["ec"].as_u64().unwrap_or(0) as usize,
                        body_end_line: s["be"].as_u64().unwrap_or(0) as usize,
                        signature: s["sig"].as_str().unwrap_or_default().to_string(),
                        doc: s["doc"].as_str().unwrap_or_default().to_string(),
                        is_definition: s["def"].as_bool().unwrap_or(true),
                        base_types: s["bases"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                        params: s["params"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                    });
                }
            }
            let mut includes = Vec::new();
            if let Some(ia) = item["incs"].as_array() {
                for inc in ia {
                    let r = inc["r"].as_str().unwrap_or_default();
                    includes.push(IncludeRef {
                        line: inc["l"].as_u64().unwrap_or(0) as usize,
                        header: inc["h"].as_str().unwrap_or_default().to_string(),
                        is_system: inc["sys"].as_bool().unwrap_or(false),
                        resolved: if r.is_empty() { None } else { Some(r.to_string()) },
                    });
                }
            }
            let mut module_imports = Vec::new();
            if let Some(ma) = item["imps"].as_array() {
                for m in ma {
                    module_imports.push(ModuleImportRef {
                        line: m["l"].as_u64().unwrap_or(0) as usize,
                        module_name: m["m"].as_str().unwrap_or_default().to_string(),
                        is_export: m["e"].as_bool().unwrap_or(false),
                        resolved: None,
                    });
                }
            }
            self.files.insert(
                file.to_string(),
                FileIndex {
                    content_hash: hash,
                    module_name,
                    symbols,
                    includes,
                    module_imports,
                },
            );
        }
        self.rebuild_derived_maps();
        Ok(true)
    }

    /// Re-indexes a single file from its live editor buffer (milliseconds).
    pub fn update_file(&mut self, file: &str, text: &str) {
        let norm = normalize(&slashes(file));
        let mut idx = index_cpp_text(&norm, text, &self.all_include_dirs, &self.root);
        idx.content_hash = khash64(text.as_bytes());
        self.files.insert(norm, idx);
        self.rebuild_derived_maps();
    }

    /// Changes with the files that `file` includes and imports, also through others, as they are on disk.
    /// Of files outside of the workspace, only those included directly from it count.
    pub fn dependency_stamp(&self, file: &str) -> u64 {
        let first = normalize(&slashes(file));
        let mut seen: HashSet<String> = HashSet::from([first.clone()]);
        let mut todo = vec![first];
        let mut found: Vec<String> = Vec::new();
        while let Some(f) = todo.pop() {
            let Some(fi) = self.files.get(&f) else { continue };
            // What wasn't there when this was indexed may be now.
            let includes = fi.includes.iter().filter_map(|i| match &i.resolved {
                Some(r) => Some(r.clone()),
                // Not with `is_file`, which remembers what folders had.
                None => find_include(dirname(&f), &i.header, &self.all_include_dirs, &self.root, |p| Path::new(p).is_file()),
            });
            let imports = fi.module_imports.iter().filter_map(|m| {
                m.resolved.clone().or_else(|| self.module_map.get(&m.module_name).cloned())
            });
            for dep in includes.chain(imports) {
                if seen.insert(dep.clone()) {
                    let meta = fs::metadata(&dep).ok();
                    let time = meta.as_ref().and_then(|m| m.modified().ok());
                    found.push(format!("{dep}\0{:?}\0{time:?}\n", meta.map(|m| m.len())));
                    todo.push(dep);
                }
            }
        }
        found.sort();
        khash64(found.concat().as_bytes())
    }

    /// Returns all translation units that `#include` the given header (available compilation contexts).
    pub fn header_contexts_for(&self, header: &str) -> Vec<String> {
        self.header_includers.get(&path_key(header)).cloned().unwrap_or_default()
    }

    /// Switches the active compilation context TU for a non-self-contained header.
    pub fn switch_header_context(&mut self, header: &str, tu: &str) {
        self.active_header_context.insert(path_key(header), normalize(&slashes(tu)));
    }

    /// Switches the active build configuration (e.g. `debug` / `release`) and reloads its `compile_commands.json`.
    pub fn switch_build_config(&mut self, config: &str) -> Result<(), String> {
        let Some(cc_path) = self.build_configs.get(config).cloned() else {
            return Err(format!(
                "unknown build config `{config}`; available: {}",
                self.build_configs.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        };
        self.active_config = Some(config.to_string());
        self.compile_db.clear();
        let mut inc_set = HashSet::new();
        self.load_single_compile_commands(&cc_path, &mut inc_set);
        self.all_include_dirs = inc_set.into_iter().collect();
        self.all_include_dirs.sort();
        Ok(())
    }

    /// Finds the `compile_commands.json` entry for a source file, or resolves a header's compilation context TU.
    pub fn compile_cmd_for(&self, file: &str) -> Option<&CompileCmd> {
        let k = path_key(file);
        if let Some(c) = self.compile_db.get(&k) {
            return Some(c);
        }
        // 1. User-selected compilation context for this header
        if let Some(tu) = self.active_header_context.get(&k) {
            if let Some(c) = self.compile_db.get(&path_key(tu)) {
                return Some(c);
            }
        }
        // 2. Auto-detected TU that `#include`s this non-self-contained header
        if let Some(includers) = self.header_includers.get(&k) {
            for tu in includers {
                if let Some(c) = self.compile_db.get(&path_key(tu)) {
                    return Some(c);
                }
            }
        }
        // 3. Nearest TU in same directory or fallback
        let dir = path_key(dirname(file));
        self.compile_db
            .values()
            .find(|c| path_key(dirname(&c.file)) == dir)
            .or_else(|| self.compile_db.values().next())
    }

    /// Finds the matching header/source or module interface/implementation counterpart for a file.
    pub fn find_switch_source_header(&self, file: &str) -> Option<String> {
        let norm = normalize(&slashes(file));
        let p = Path::new(&norm);
        let ext = p.extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
        let stem = p.file_stem().and_then(|s| s.to_str())?;
        let dir = dirname(&norm);
        let targets: &[&str] = match ext.as_str() {
            "h" | "hh" | "hpp" | "hxx" | "ipp" | "inl" => &["cpp", "cc", "cxx", "c", "mm", "m", "cppm", "ixx"],
            "c" | "cc" | "cpp" | "cxx" | "mm" | "m" => &["hpp", "h", "hh", "hxx", "cppm", "ixx"],
            "cppm" | "ixx" => &["cpp", "cc", "cxx", "hpp", "h"],
            _ => return None,
        };
        for t in targets {
            let cand = normalize(&slashes(&join(dir, &format!("{stem}.{t}"))));
            if is_file(&cand) {
                return Some(cand);
            }
        }
        for f in self.files.keys() {
            let fp = Path::new(f);
            if fp.file_stem().and_then(|s| s.to_str()) == Some(stem) {
                if let Some(fe) = fp.extension().and_then(|e| e.to_str()) {
                    if targets.iter().any(|t| fe.eq_ignore_ascii_case(t)) {
                        return Some(f.clone());
                    }
                }
            }
        }
        None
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

    /// Resolves forward declarations first (for `textDocument/declaration`), falling back to definitions.
    pub fn find_declarations(&self, name: &str, current_file: &str) -> Vec<&CppSymbol> {
        let mut all = self.find_definitions(name, current_file);
        all.sort_by_key(|s| u8::from(s.is_definition));
        all
    }

    /// Returns supertypes (base classes/structs) for Type Hierarchy.
    pub fn find_supertypes(&self, name: &str) -> Vec<&CppSymbol> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for sym in self.find_definitions(name, "") {
            for base in &sym.base_types {
                let short = base.rsplit("::").next().unwrap_or(base);
                for bsym in self.find_definitions(short, &sym.file) {
                    if matches!(bsym.kind, SYM_CLASS | SYM_STRUCT) && seen.insert((bsym.file.clone(), bsym.line)) {
                        out.push(bsym);
                    }
                }
            }
        }
        out
    }

    /// Returns subtypes (derived classes/structs) for Type Hierarchy.
    pub fn find_subtypes(&self, name: &str) -> Vec<&CppSymbol> {
        let mut out = Vec::new();
        for fi in self.files.values() {
            for sym in &fi.symbols {
                if matches!(sym.kind, SYM_CLASS | SYM_STRUCT)
                    && sym.base_types.iter().any(|b| b == name || b.rsplit("::").next() == Some(name))
                {
                    out.push(sym);
                }
            }
        }
        out
    }

    /// Finds incoming callers `(caller_symbol, call_line, call_col, call_end_col)` for Call Hierarchy.
    pub fn find_incoming_calls(
        &self,
        callee_name: &str,
        live_buffers: &HashMap<String, String>,
    ) -> Vec<(&CppSymbol, usize, usize, usize)> {
        let refs = self.find_references(callee_name, live_buffers);
        let mut out = Vec::new();
        for (file, line, col, end_col) in refs {
            let Some(fi) = self.files.get(&file) else { continue };
            // Find enclosing function/method whose body spans `line`.
            for sym in &fi.symbols {
                if matches!(sym.kind, SYM_FUNCTION | SYM_METHOD)
                    && sym.is_definition
                    && line > sym.line
                    && line <= sym.body_end_line
                    && sym.name != callee_name
                {
                    out.push((sym, line, col, end_col));
                    break;
                }
            }
        }
        out
    }

    /// Finds outgoing calls `(callee_symbol, call_line, call_col, call_end_col)` inside `caller_sym`.
    pub fn find_outgoing_calls(
        &self,
        caller_sym: &CppSymbol,
        live_buffers: &HashMap<String, String>,
    ) -> Vec<(&CppSymbol, usize, usize, usize)> {
        let text_owned;
        let text = if let Some(t) = live_buffers.get(&caller_sym.file) {
            t.as_str()
        } else if let Ok(t) = fs::read_to_string(&caller_sym.file) {
            text_owned = t;
            text_owned.as_str()
        } else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for (ln, raw) in text.lines().enumerate() {
            if ln <= caller_sym.line || ln > caller_sym.body_end_line {
                continue;
            }
            let code = strip_line_comment(raw);
            let b = code.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                    let start = i;
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                    let ident = &code[start..i];
                    let mut j = i;
                    while j < b.len() && b[j] == b' ' {
                        j += 1;
                    }
                    if j < b.len() && b[j] == b'(' && ident != caller_sym.name && is_valid_ident(ident) {
                        if let Some(callee) = self
                            .find_definitions(ident, &caller_sym.file)
                            .into_iter()
                            .find(|s| matches!(s.kind, SYM_FUNCTION | SYM_METHOD))
                        {
                            out.push((callee, ln, start, i));
                        }
                    }
                } else {
                    i += 1;
                }
            }
        }
        out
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

    /// Computes call-site parameter name inlay hints for lines in `[start_line..=end_line]`.
    pub fn compute_inlay_hints(
        &self,
        file: &str,
        text: &str,
        start_line: usize,
        end_line: usize,
    ) -> Vec<InlayHintItem> {
        let mut hints = Vec::new();
        for (ln, raw) in text.lines().enumerate() {
            if ln < start_line || ln > end_line {
                continue;
            }
            let code = strip_line_comment(raw);
            let trimmed = code.trim();
            if trimmed.starts_with('#') || trimmed.is_empty() {
                continue;
            }
            // Skip function declarations/definitions themselves.
            if parse_func_decl(trimmed).is_some() {
                continue;
            }
            let b = code.as_bytes();
            let mut i = 0;
            let mut in_str = false;
            while i < b.len() {
                if b[i] == b'"' && (i == 0 || b[i - 1] != b'\\') {
                    in_str = !in_str;
                    i += 1;
                    continue;
                }
                if in_str {
                    i += 1;
                    continue;
                }
                if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                    let start = i;
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                    let ident = &code[start..i];
                    if i < b.len() && b[i] == b'(' && is_valid_ident(ident) {
                        if let Some(sym) = self
                            .find_definitions(ident, file)
                            .into_iter()
                            .find(|s| matches!(s.kind, SYM_FUNCTION | SYM_METHOD) && !s.params.is_empty())
                        {
                            // Extract top-level argument start columns inside `(...)`.
                            let arg_cols = split_call_arg_positions(code, i + 1);
                            for (p_idx, col) in arg_cols.into_iter().enumerate() {
                                if let Some(pname) = sym.params.get(p_idx) {
                                    if !pname.is_empty() {
                                        hints.push(InlayHintItem {
                                            line: ln,
                                            col,
                                            label: format!("{pname}:"),
                                            kind: 2, // Parameter
                                        });
                                    }
                                }
                            }
                        }
                    }
                } else {
                    i += 1;
                }
            }
        }
        hints
    }

    /// Computes delta-encoded LSP Semantic Tokens (`[dLine, dStart, len, tokType, tokMod]`) for `text`.
    pub fn compute_semantic_tokens(
        &self,
        text: &str,
        start_line: usize,
        end_line: usize,
    ) -> Vec<u32> {
        let mut raw_tokens: Vec<(usize, usize, usize, u32, u32)> = Vec::new();
        let mut in_block_comment = false;

        for (ln, raw) in text.lines().enumerate() {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            let b = line.as_bytes();
            let mut i = 0;
            let emit = ln >= start_line && ln <= end_line;

            while i < b.len() {
                if in_block_comment {
                    let s = i;
                    if let Some(off) = line[i..].find("*/") {
                        let e = i + off + 2;
                        if emit {
                            raw_tokens.push((ln, s, e - s, TOK_COMMENT, 0));
                        }
                        in_block_comment = false;
                        i = e;
                    } else {
                        if emit && b.len() > s {
                            raw_tokens.push((ln, s, b.len() - s, TOK_COMMENT, 0));
                        }
                        break;
                    }
                    continue;
                }
                if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
                    if emit {
                        raw_tokens.push((ln, i, b.len() - i, TOK_COMMENT, 0));
                    }
                    break;
                }
                if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
                    let s = i;
                    if let Some(off) = line[i + 2..].find("*/") {
                        let e = i + 2 + off + 2;
                        if emit {
                            raw_tokens.push((ln, s, e - s, TOK_COMMENT, 0));
                        }
                        i = e;
                    } else {
                        if emit {
                            raw_tokens.push((ln, s, b.len() - s, TOK_COMMENT, 0));
                        }
                        in_block_comment = true;
                        break;
                    }
                    continue;
                }
                if b[i] == b'"' || b[i] == b'\'' {
                    let q = b[i];
                    let s = i;
                    i += 1;
                    while i < b.len() {
                        if b[i] == b'\\' && i + 1 < b.len() {
                            i += 2;
                            continue;
                        }
                        if b[i] == q {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    if emit {
                        raw_tokens.push((ln, s, i - s, TOK_STRING, 0));
                    }
                    continue;
                }
                if b[i].is_ascii_digit() {
                    let s = i;
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                        i += 1;
                    }
                    if emit {
                        raw_tokens.push((ln, s, i - s, TOK_NUMBER, 0));
                    }
                    continue;
                }
                if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                    let s = i;
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                    if emit {
                        let word = &line[s..i];
                        if is_cpp_keyword(word) {
                            raw_tokens.push((ln, s, i - s, TOK_KEYWORD, 0));
                        } else if let Some(entries) = self.by_name.get(word) {
                            if let Some((f, idx)) = entries.first() {
                                if let Some(sym) = self.files.get(f).and_then(|fi| fi.symbols.get(*idx)) {
                                    let tt = match sym.kind {
                                        SYM_NAMESPACE => TOK_NAMESPACE,
                                        SYM_CLASS => TOK_CLASS,
                                        SYM_STRUCT => TOK_STRUCT,
                                        SYM_ENUM => TOK_ENUM,
                                        SYM_FUNCTION => TOK_FUNCTION,
                                        SYM_METHOD => TOK_METHOD,
                                        SYM_CONSTANT => TOK_MACRO,
                                        _ => TOK_TYPE,
                                    };
                                    let tm = if sym.line == ln && sym.col == s { 2 } else { 0 };
                                    raw_tokens.push((ln, s, i - s, tt, tm));
                                }
                            }
                        }
                    }
                    continue;
                }
                i += 1;
            }
        }

        // Delta-encode per LSP 3.16–3.18 specification.
        let mut data = Vec::with_capacity(raw_tokens.len() * 5);
        let mut prev_line = 0usize;
        let mut prev_start = 0usize;
        for (ln, col, len, tt, tm) in raw_tokens {
            let d_line = ln - prev_line;
            let d_start = if d_line == 0 { col - prev_start } else { col };
            data.push(d_line as u32);
            data.push(d_start as u32);
            data.push(len as u32);
            data.push(tt);
            data.push(tm);
            prev_line = ln;
            prev_start = col;
        }
        data
    }

    pub fn load_compile_commands(&mut self) {
        self.build_configs.clear();
        self.compile_db.clear();

        let mut discovered: Vec<(String, String)> = Vec::new();
        let root_cc = join(&self.root, "compile_commands.json");
        if is_file(&root_cc) {
            discovered.push(("root".into(), root_cc));
        }

        // Auto-discover `compile_commands.json` in all immediate subdirectories (respecting nested kaon.toml/clice.toml boundaries)
        // and inside `build/<config>/compile_commands.json`.
        if let Ok(entries) = fs::read_dir(&self.root) {
            for e in entries.flatten() {
                if !e.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if matches!(name.as_str(), ".git" | ".kaon" | ".clice" | "target" | "node_modules") {
                    continue;
                }
                let sub = join(&self.root, &name);
                // Nested subproject boundary (like clice.toml / kaon.toml)
                if is_file(&join(&sub, "clice.toml")) || is_file(&join(&sub, "kaon.toml")) {
                    continue;
                }
                let cc = join(&sub, "compile_commands.json");
                if is_file(&cc) {
                    discovered.push((name.clone(), cc));
                }
                if name == "build" || name == "out" {
                    if let Ok(sub_entries) = fs::read_dir(&sub) {
                        for se in sub_entries.flatten() {
                            if se.file_type().is_ok_and(|t| t.is_dir()) {
                                let cfg = se.file_name().to_string_lossy().into_owned();
                                let sub_cc = join(&join(&sub, &cfg), "compile_commands.json");
                                if is_file(&sub_cc) {
                                    discovered.push((format!("{name}/{cfg}"), sub_cc));
                                }
                            }
                        }
                    }
                }
            }
        }

        discovered.sort_by(|a, b| a.0.cmp(&b.0));
        for (tag, path) in &discovered {
            self.build_configs.insert(tag.clone(), path.clone());
        }
        if discovered.is_empty() {
            return;
        }

        let mut inc_set = HashSet::new();
        if let Some(active) = self.active_config.clone() {
            if let Some(p) = self.build_configs.get(&active).cloned() {
                self.load_single_compile_commands(&p, &mut inc_set);
            }
        } else {
            self.active_config = Some(discovered[0].0.clone());
            // Load all discovered databases (first config wins on duplicate keys so primary build takes precedence).
            for (_, p) in discovered.iter().rev() {
                self.load_single_compile_commands(p, &mut inc_set);
            }
        }
        self.all_include_dirs = inc_set.into_iter().collect();
        self.all_include_dirs.sort();
    }

    fn load_single_compile_commands(&mut self, cc_path: &str, inc_set: &mut HashSet<String>) {
        let Ok(text) = fs::read_to_string(cc_path) else { return };
        let Ok(val) = json::from_str::<Json>(&text) else { return };
        let Some(arr) = val.as_array() else { return };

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
                split_command(cmd, cfg!(windows))
            } else {
                continue;
            };
            if argv.is_empty() {
                continue;
            }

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
    }
}

/// Computes hierarchical selection ranges (`(start_line, start_col, end_line, end_col)`) from innermost to outermost.
pub fn compute_selection_ranges(text: &str, line: usize, col: usize) -> Vec<(usize, usize, usize, usize)> {
    let lines: Vec<&str> = text.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let ln = line.min(lines.len() - 1);
    let cur = lines[ln];
    let c = col.min(cur.len());
    let mut chain: Vec<(usize, usize, usize, usize)> = Vec::new();

    // 1. Word at cursor
    let b = cur.as_bytes();
    let mut ws = c;
    while ws > 0 && (b[ws - 1].is_ascii_alphanumeric() || b[ws - 1] == b'_') {
        ws -= 1;
    }
    let mut we = c;
    while we < b.len() && (b[we].is_ascii_alphanumeric() || b[we] == b'_') {
        we += 1;
    }
    if we > ws {
        chain.push((ln, ws, ln, we));
    }

    // 2. Enclosing parentheses `(...)` on the same line
    if let Some(lp) = cur[..c].rfind('(') {
        if let Some(rp_rel) = cur[c..].find(')') {
            let rp = c + rp_rel + 1;
            if chain.last() != Some(&(ln, lp, ln, rp)) {
                chain.push((ln, lp, ln, rp));
            }
        }
    }

    // 3. Full trimmed line
    let trimmed_start = cur.len() - cur.trim_start().len();
    let trimmed_end = cur.trim_end().len();
    if trimmed_end > trimmed_start && chain.last() != Some(&(ln, trimmed_start, ln, trimmed_end)) {
        chain.push((ln, trimmed_start, ln, trimmed_end));
    }

    // 4. Enclosing `{ ... }` blocks from innermost to outermost
    let mut opens: Vec<(usize, usize)> = Vec::new();
    let mut enclosing: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (li, l) in lines.iter().enumerate() {
        let code = strip_line_comment(l);
        for (ci, ch) in code.bytes().enumerate() {
            if ch == b'{' {
                opens.push((li, ci));
            } else if ch == b'}' {
                if let Some((sl, sc)) = opens.pop() {
                    if (sl < ln || (sl == ln && sc <= c)) && (li > ln || (li == ln && ci >= c)) {
                        enclosing.push((sl, sc, li, ci + 1));
                    }
                }
            }
        }
    }
    for r in enclosing {
        if chain.last() != Some(&r) {
            chain.push(r);
        }
    }

    // 5. Full document
    let full = (0, 0, lines.len() - 1, lines.last().map_or(0, |l| l.len()));
    if chain.last() != Some(&full) {
        chain.push(full);
    }
    chain
}

/// Computes folding ranges for `{ ... }` blocks, `#if...#endif` (including C++23 `#elifdef`/`#elifndef`),
/// multi-line comments, and `#include` / `import` blocks.
pub fn compute_folding_ranges(text: &str) -> Vec<FoldingRange> {
    let mut ranges = Vec::new();
    let mut brace_stack: Vec<usize> = Vec::new();
    let mut if_stack: Vec<usize> = Vec::new();
    let mut comment_start: Option<usize> = None;
    let mut inc_start: Option<usize> = None;
    let mut inc_last: usize = 0;

    for (ln, raw) in text.lines().enumerate() {
        let t = raw.trim();
        if t.starts_with("#include") || t.starts_with("import ") || t.starts_with("export import ") {
            if inc_start.is_none() {
                inc_start = Some(ln);
            }
            inc_last = ln;
        } else if let Some(s) = inc_start.take() {
            if inc_last > s {
                ranges.push(FoldingRange { start_line: s, end_line: inc_last, kind: "imports" });
            }
        }

        if t.starts_with("/*") && !t.contains("*/") {
            comment_start = Some(ln);
        } else if let Some(s) = comment_start {
            if t.contains("*/") {
                if ln > s {
                    ranges.push(FoldingRange { start_line: s, end_line: ln, kind: "comment" });
                }
                comment_start = None;
            }
            continue;
        }

        if t.starts_with("#if") {
            if_stack.push(ln);
            continue;
        }
        if t.starts_with("#endif") {
            if let Some(s) = if_stack.pop() {
                if ln > s {
                    ranges.push(FoldingRange { start_line: s, end_line: ln, kind: "region" });
                }
            }
            continue;
        }

        let code = strip_line_comment(t);
        let (opens, closes) = count_braces(code);
        for _ in 0..opens {
            brace_stack.push(ln);
        }
        for _ in 0..closes {
            if let Some(s) = brace_stack.pop() {
                if ln > s {
                    ranges.push(FoldingRange { start_line: s, end_line: ln, kind: "region" });
                }
            }
        }
    }
    if let Some(s) = inc_start {
        if inc_last > s {
            ranges.push(FoldingRange { start_line: s, end_line: inc_last, kind: "imports" });
        }
    }
    ranges
}

fn split_call_arg_positions(code: &str, start_after_lparen: usize) -> Vec<usize> {
    let b = code.as_bytes();
    let mut pos = Vec::new();
    let mut i = start_after_lparen;
    while i < b.len() && b[i] == b' ' {
        i += 1;
    }
    if i >= b.len() || b[i] == b')' {
        return pos;
    }
    pos.push(i);
    let mut depth = 0usize;
    let mut in_str = false;
    while i < b.len() {
        if b[i] == b'"' && (i == 0 || b[i - 1] != b'\\') {
            in_str = !in_str;
        } else if !in_str {
            match b[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => {
                    let mut next = i + 1;
                    while next < b.len() && b[next] == b' ' {
                        next += 1;
                    }
                    if next < b.len() && b[next] != b')' {
                        pos.push(next);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    pos
}

fn is_cpp_keyword(w: &str) -> bool {
    matches!(
        w,
        "alignas" | "alignof" | "and" | "auto" | "bitand" | "bitor" | "bool" | "break" | "case"
            | "catch" | "char" | "char8_t" | "char16_t" | "char32_t" | "class" | "co_await"
            | "co_return" | "co_yield" | "compl" | "concept" | "const" | "const_cast" | "consteval"
            | "constexpr" | "constinit" | "continue" | "decltype" | "default" | "delete" | "do"
            | "double" | "dynamic_cast" | "else" | "enum" | "explicit" | "export" | "extern"
            | "false" | "final" | "float" | "for" | "friend" | "if" | "import" | "inline" | "int"
            | "long" | "module" | "mutable" | "namespace" | "new" | "noexcept" | "not" | "not_eq"
            | "nullptr" | "operator" | "or" | "override" | "private" | "protected" | "public"
            | "reinterpret_cast" | "requires" | "return" | "short" | "signed" | "sizeof" | "static"
            | "static_assert" | "static_cast" | "struct" | "switch" | "template" | "this"
            | "thread_local" | "throw" | "true" | "try" | "typedef" | "typeid" | "typename"
            | "union" | "unsigned" | "using" | "virtual" | "void" | "volatile" | "wchar_t"
            | "while" | "xor"
    )
}

/// Splits the `command` of `compile_commands.json` as the system does: a program on Windows, or a shell elsewhere.
fn split_command(cmd: &str, windows: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    // Also set by quotes with nothing in them.
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // Backslashes only escape in front of a double quote: 2n of them are n, and one more makes it a character.
            '\\' if windows => {
                let mut n = 1;
                while chars.next_if_eq(&'\\').is_some() {
                    n += 1;
                }
                let before_quote = chars.peek() == Some(&'"');
                cur.extend(std::iter::repeat_n('\\', if before_quote { n / 2 } else { n }));
                if before_quote && n % 2 == 1 {
                    cur.extend(chars.next());
                }
                started = true;
            }
            '\\' if quote != Some('\'') => {
                match chars.next() {
                    // In double quotes it stays in front of most characters.
                    Some(n) if quote.is_some() && !"\"\\$`\n".contains(n) => cur.extend(['\\', n]),
                    Some('\n') => {}
                    Some(n) => cur.push(n),
                    None => {}
                }
                started = true;
            }
            '"' | '\'' if quote == Some(c) => quote = None,
            '"' if quote.is_none() => (quote, started) = (Some(c), true),
            '\'' if quote.is_none() && !windows => (quote, started) = (Some(c), true),
            ' ' | '\t' | '\n' if quote.is_none() => {
                if std::mem::take(&mut started) {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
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
            if !matches!(name.as_str(), ".git" | ".kaon" | ".clice" | "build" | "builddir" | "target" | "node_modules" | ".cache") {
                collect_cpp_files(&path, out);
            }
        } else if is_cpp_file(&path) {
            out.push(path);
        }
    }
}

/// Indexes a single C/C++/C++23/ObjC file's symbols, modules, concepts, doc comments,
/// inheritance, params (including C++23 `deducing this`), body spans, `#include`s, and `import`s.
pub fn index_cpp_text(file: &str, text: &str, include_dirs: &[String], root: &str) -> FileIndex {
    let mut symbols: Vec<CppSymbol> = Vec::new();
    let mut includes = Vec::new();
    let mut module_imports = Vec::new();
    let mut module_name: Option<String> = None;
    let file_dir = dirname(file);

    let mut scope_stack: Vec<(Option<String>, usize, Option<usize>)> = Vec::new(); // (name, entry_depth, sym_idx)
    let mut brace_depth: usize = 0;
    let mut doc_lines: Vec<String> = Vec::new();
    let mut in_block_comment = false;

    for (line_idx, raw) in text.lines().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();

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
                        body_end_line: line_idx,
                        signature: trimmed.to_string(),
                        doc: take_doc(&mut doc_lines),
                        is_definition: true,
                        base_types: Vec::new(),
                        params: Vec::new(),
                    });
                }
            }
            doc_lines.clear();
            continue;
        }

        let raw_code = strip_line_comment(trimmed);
        let is_export_line = strip_kw(raw_code, "export").is_some();
        let code = strip_kw(raw_code, "export").unwrap_or(raw_code);
        let prefix = current_scope_prefix(&scope_stack);
        let mut entered_scope: Option<(Option<String>, usize)> = None;

        // C++20/23 named module declaration: `export module math;` / `module math:part;`
        if let Some(rest) = strip_kw(code, "module") {
            let mname = rest.split(';').next().unwrap_or("").trim();
            if !mname.is_empty() && !mname.starts_with(':') && !mname.contains(' ') {
                if module_name.is_none() {
                    module_name = Some(mname.to_string());
                }
                let col = line.find(mname).unwrap_or(0);
                symbols.push(CppSymbol {
                    name: mname.to_string(),
                    qualified: mname.to_string(),
                    kind: SYM_MODULE,
                    file: file.to_string(),
                    line: line_idx,
                    col,
                    end_col: col + mname.len(),
                    body_end_line: line_idx,
                    signature: raw_code.to_string(),
                    doc: take_doc(&mut doc_lines),
                    is_definition: is_export_line,
                    base_types: Vec::new(),
                    params: Vec::new(),
                });
                continue;
            }
        }
        // C++20/23 module import: `import std;` / `export import math;` / `import :part;`
        if let Some(rest) = strip_kw(code, "import") {
            let target = rest.split(';').next().unwrap_or("").trim();
            if !target.is_empty() && !target.starts_with('<') && !target.starts_with('"') {
                module_imports.push(ModuleImportRef {
                    line: line_idx,
                    module_name: target.to_string(),
                    is_export: is_export_line,
                    resolved: None,
                });
                doc_lines.clear();
                continue;
            }
        }

        // C++20/23 `concept Name = ...`
        if let Some(rest) = strip_kw(code, "concept") {
            if let Some((lhs, _)) = rest.split_once('=') {
                let name = lhs.trim();
                if is_valid_ident(name) {
                    let col = line.find(name).unwrap_or(0);
                    symbols.push(CppSymbol {
                        name: name.to_string(),
                        qualified: qualify(&prefix, name),
                        kind: SYM_INTERFACE,
                        file: file.to_string(),
                        line: line_idx,
                        col,
                        end_col: col + name.len(),
                        body_end_line: line_idx,
                        signature: raw_code.to_string(),
                        doc: take_doc(&mut doc_lines),
                        is_definition: true,
                        base_types: Vec::new(),
                        params: Vec::new(),
                    });
                    doc_lines.clear();
                    continue;
                }
            }
        }

        if let Some(rest) = strip_kw(code, "namespace") {
            let name_part = rest.split(['{', ';']).next().unwrap_or("").trim();
            if !name_part.is_empty() && !name_part.contains('=') {
                let short = name_part.rsplit("::").next().unwrap_or(name_part);
                if is_valid_ident(short) {
                    let col = line.find(short).unwrap_or(0);
                    let qual = qualify(&prefix, name_part);
                    let idx = symbols.len();
                    symbols.push(CppSymbol {
                        name: short.to_string(),
                        qualified: qual,
                        kind: SYM_NAMESPACE,
                        file: file.to_string(),
                        line: line_idx,
                        col,
                        end_col: col + short.len(),
                        body_end_line: line_idx,
                        signature: format!("namespace {name_part}"),
                        doc: take_doc(&mut doc_lines),
                        is_definition: true,
                        base_types: Vec::new(),
                        params: Vec::new(),
                    });
                    entered_scope = Some((Some(name_part.to_string()), idx));
                }
            }
        } else if let Some((kind, name, is_def, bases)) = parse_type_decl(code) {
            let col = line.find(&name).unwrap_or(0);
            let qual = qualify(&prefix, &name);
            let kw = match kind {
                SYM_CLASS => "class",
                SYM_STRUCT => "struct",
                _ => "enum",
            };
            let idx = symbols.len();
            symbols.push(CppSymbol {
                name: name.clone(),
                qualified: qual,
                kind,
                file: file.to_string(),
                line: line_idx,
                col,
                end_col: col + name.len(),
                body_end_line: line_idx,
                signature: format!("{kw} {name}"),
                doc: take_doc(&mut doc_lines),
                is_definition: is_def,
                base_types: bases,
                params: Vec::new(),
            });
            if is_def && kind != SYM_ENUM {
                entered_scope = Some((Some(name), idx));
            }
        } else if let Some(rest) = strip_kw(code, "using") {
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
                            body_end_line: line_idx,
                            signature: raw_code.to_string(),
                            doc: take_doc(&mut doc_lines),
                            is_definition: true,
                            base_types: Vec::new(),
                            params: Vec::new(),
                        });
                    }
                }
            }
        } else if let Some((name, is_def, sig, params)) = parse_func_decl(code) {
            let col = line.find(&name).unwrap_or(0);
            let in_class = scope_stack.iter().any(|(s, _, _)| s.is_some());
            let kind = if in_class && !name.contains("::") { SYM_METHOD } else { SYM_FUNCTION };
            let short = name.rsplit("::").next().unwrap_or(&name).to_string();
            let qual = if name.contains("::") { name.clone() } else { qualify(&prefix, &short) };
            let idx = symbols.len();
            symbols.push(CppSymbol {
                name: short,
                qualified: qual,
                kind,
                file: file.to_string(),
                line: line_idx,
                col,
                end_col: col + name.len(),
                body_end_line: line_idx,
                signature: sig,
                doc: take_doc(&mut doc_lines),
                is_definition: is_def,
                base_types: Vec::new(),
                params,
            });
            if is_def {
                entered_scope = Some((None, idx));
            }
        }

        let (opens, closes) = count_braces(code);
        if opens > 0 {
            if let Some((sc, sym_idx)) = entered_scope {
                scope_stack.push((sc, brace_depth + 1, Some(sym_idx)));
            }
        }
        brace_depth += opens;
        brace_depth = brace_depth.saturating_sub(closes);
        while let Some(&(_, d, sym_idx)) = scope_stack.last() {
            if brace_depth < d {
                if let Some(si) = sym_idx {
                    symbols[si].body_end_line = line_idx;
                }
                scope_stack.pop();
            } else {
                break;
            }
        }
        if !code.starts_with("template") && !code.starts_with("[[") && !code.starts_with("requires") {
            doc_lines.clear();
        }
    }

    FileIndex {
        content_hash: khash64(text.as_bytes()),
        module_name,
        symbols,
        includes,
        module_imports,
    }
}

fn take_doc(lines: &mut Vec<String>) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        std::mem::take(lines).join("\n")
    }
}

fn current_scope_prefix(stack: &[(Option<String>, usize, Option<usize>)]) -> String {
    stack
        .iter()
        .filter_map(|(s, _, _)| s.as_deref())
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
            "if" | "else" | "for" | "while" | "switch" | "case" | "return" | "catch" | "try"
                | "sizeof" | "alignof" | "decltype" | "static_assert" | "delete" | "new"
        )
}

fn parse_type_decl(code: &str) -> Option<(i64, String, bool, Vec<String>)> {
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
    let mut bases = Vec::new();
    if kind != SYM_ENUM {
        if let Some(pos) = rest.find(':') {
            let is_scope = rest.as_bytes().get(pos + 1) == Some(&b':');
            if !is_scope {
                let after = rest[pos + 1..].split('{').next().unwrap_or("");
                for part in after.split(',') {
                    let cleaned = part
                        .split_whitespace()
                        .filter(|w| !matches!(*w, "public" | "protected" | "private" | "virtual"))
                        .last()
                        .unwrap_or("");
                    let base = cleaned.split('<').next().unwrap_or("").trim();
                    if !base.is_empty() && is_valid_ident(base.rsplit("::").next().unwrap_or(base)) {
                        bases.push(base.to_string());
                    }
                }
            }
        }
    }
    let is_def = code.contains('{') || !code.ends_with(';');
    Some((kind, name.to_string(), is_def, bases))
}

fn parse_param_names(param_str: &str) -> Vec<String> {
    let trimmed = param_str.trim();
    if trimmed.is_empty() || trimmed == "void" {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let b = trimmed.as_bytes();
    for i in 0..=b.len() {
        let at_end = i == b.len();
        if !at_end {
            match b[i] {
                b'<' | b'(' | b'[' => depth += 1,
                b'>' | b')' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if at_end || (b[i] == b',' && depth == 0) {
            let seg = trimmed[start..i].split('=').next().unwrap_or("").trim();
            // Skip C++23 explicit object parameter (`this auto&& self` / `this Self& self`) from call-site inlay hints
            if strip_kw(seg, "this").is_some() {
                start = i + 1;
                continue;
            }
            let pname = seg
                .split_whitespace()
                .last()
                .unwrap_or("")
                .trim_start_matches(['*', '&'])
                .trim_end_matches("[]");
            if is_valid_ident(pname) && !is_cpp_keyword(pname) {
                out.push(pname.to_string());
            } else {
                out.push(String::new());
            }
            start = i + 1;
        }
    }
    out
}

fn parse_func_decl(code: &str) -> Option<(String, bool, String, Vec<String>)> {
    for kw in [
        "if", "else", "for", "while", "switch", "return", "catch", "case", "typedef", "friend",
        "delete", "co_return", "co_await",
    ] {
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
    let raw_name = before.split_whitespace().last()?;
    let name = raw_name.trim_start_matches(['*', '&']);
    let check_part = name.rsplit("::").next().unwrap_or(name).trim_start_matches('~');
    if !is_valid_ident(check_part) {
        return None;
    }
    let has_prefix = before.len() > raw_name.len();
    let is_ctor_dtor = name.contains("::") || name.starts_with('~');
    if !has_prefix && !is_ctor_dtor {
        return None;
    }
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
    let params = parse_param_names(&code[lparen + 1..rparen]);
    Some((name.to_string(), is_def, sig, params))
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
    find_include(file_dir, header, include_dirs, root, is_file)
}

fn find_include(
    file_dir: &str,
    header: &str,
    include_dirs: &[String],
    root: &str,
    is_file: impl Fn(&str) -> bool,
) -> Option<String> {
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

/// Whether a byte is part of an identifier. Those of characters outside ASCII are, as in `año`.
pub fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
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
                let left_ok = i == 0 || !is_ident_byte(b[i - 1]);
                let right_ok = i + ilen == b.len() || !is_ident_byte(b[i + ilen]);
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
    fn indexes_cpp_namespaces_classes_inheritance_params_and_includes() {
        let src = r#"
#include "math.hpp"
#include <vector>

namespace engine {
class Entity {};
/// Computes dot product of two 3D vectors.
struct Vec3 : public Entity {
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
        let vec3 = idx.symbols.iter().find(|s| s.name == "Vec3").expect("Vec3");
        assert_eq!(vec3.qualified, "engine::Vec3");
        assert_eq!(vec3.base_types, vec!["Entity"]);
        assert!(vec3.doc.contains("dot product"));

        let add = idx.symbols.iter().find(|s| s.name == "add").expect("add");
        assert_eq!(add.params, vec!["a", "b"]);
        assert!(add.body_end_line >= add.line);
    }

    #[test]
    fn finds_references_skipping_comments_and_strings() {
        let src = "int add(int a, int b);\n// add in comment\nconst char* s = \"add\";\nint x = add(1, 2);\n";
        let mut refs = Vec::new();
        scan_ident_refs("/a.cpp", src, "add", &mut refs);
        assert_eq!(refs.len(), 2);
    }

    #[test]
    fn identifiers_can_have_characters_outside_ascii() {
        let mut out = Vec::new();
        scan_ident_refs("a.cpp", "int año = 1, a = año;", "a", &mut out);
        assert_eq!(out, [("a.cpp".to_string(), 0, 14, 15)]);
    }

    #[test]
    fn splits_commands_as_the_system_does() {
        let win = |c: &str| split_command(c, true);
        assert_eq!(win(r#"clang++ "-DV=\"1.0 b\"" -DP=c\\d "C:\a b\x.cpp" """#), ["clang++", r#"-DV="1.0 b""#, r"-DP=c\\d", r"C:\a b\x.cpp", ""]);
        assert_eq!(win(r#"a "b\\" it's"#), ["a", r"b\", "it's"]);
        let sh = |c: &str| split_command(c, false);
        assert_eq!(sh(r#"g++ '-DV="1.0"' -DW=\"x\" "a\"b\c" 'it'\''s' ''"#), ["g++", r#"-DV="1.0""#, r#"-DW="x""#, r#"a"b\c"#, "it's", ""]);
        assert_eq!(sh(r"a\ b  c"), ["a b", "c"]);
    }

    #[test]
    fn dependency_stamp_follows_headers() {
        let dir = normalize(&slashes(&std::env::temp_dir().join(format!("kaon_stamp_{}", std::process::id())).to_string_lossy()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |f: &str, t: &str| fs::write(join(&dir, f), t).unwrap();
        write("a.cpp", "#include \"a.h\"\n#include \"later.h\"\n");
        write("a.h", "#include \"b.h\"\n");
        write("b.h", "int b;\n");
        write("other.h", "int o;\n");
        let mut ws = CppWorkspaceIndex::new(&dir);
        ws.index_workspace();
        let stamp = || ws.dependency_stamp(&join(&dir, "a.cpp"));
        let first = stamp();
        write("other.h", "int other;\n");
        assert_eq!(stamp(), first);
        write("b.h", "int bb;\n");
        let second = stamp();
        assert_ne!(second, first);
        write("later.h", "");
        assert_ne!(stamp(), second);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn computes_inlay_hints_and_folding_ranges() {
        let mut ws = CppWorkspaceIndex::new("/proj");
        let src = "#include <a>\n#include <b>\nint add(int lhs, int rhs) {\n  return lhs + rhs;\n}\nint main() {\n  return add(10, 20);\n}\n";
        ws.update_file("/proj/a.cpp", src);
        let hints = ws.compute_inlay_hints("/proj/a.cpp", src, 0, 10);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].label, "lhs:");
        assert_eq!(hints[1].label, "rhs:");

        let folds = compute_folding_ranges(src);
        assert!(folds.iter().any(|f| f.kind == "imports" && f.start_line == 0 && f.end_line == 1));
        assert!(folds.iter().any(|f| f.kind == "region" && f.start_line == 2 && f.end_line == 4));
    }
}
