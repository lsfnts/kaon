//! Zero-dependency parallel C/C++/ObjC workspace symbol, include, type/call hierarchy,
//! semantic-token, inlay-hint, folding-range, and reference indexer.
//!
//! Powers BOTH Kaon's LSP 3.18 server (`src/lsp.rs`) and LSIF 0.6.0 index emitter (`src/lsif.rs`).

use crate::cas::{CompressionProfile, decode_kcas, encode_kcas_profile, khash64};
use crate::fmt::is_cpp_file;
use crate::json;
use crate::json::Value as Json;
use crate::live::timed;
use crate::util::{dirname, is_file, join, mkdir, normalize, slashes};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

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

impl FileIndex {
    /// The module, or part of one, that others get by importing it.
    pub fn provides(&self) -> Option<&String> {
        let is_exported = || self.symbols.iter().any(|s| s.kind == SYM_MODULE && s.is_definition);
        self.module_name.as_ref().filter(|m| m.contains(':') || is_exported())
    }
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
    /// Whether the saved index was up to date.
    pub is_saved: bool,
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

/// At the start of a saved index, with the version of its format.
const INDEX_MAGIC: &[u8] = b"KIDX3\n";

/// Compresses what `pack` gave, and writes it. Returns the size.
pub fn save_packed(path: &str, packed: &[u8]) -> Result<usize, String> {
    let parent = dirname(path);
    if !parent.is_empty() {
        let _ = mkdir(parent);
    }
    let encoded = timed("compressing the index", || encode_kcas_profile(packed, CompressionProfile::Deep));
    let tmp = format!("{path}.tmp.{}", std::process::id());
    fs::write(&tmp, &encoded).map_err(|e| format!("write {tmp}: {e}"))?;
    let _ = fs::rename(&tmp, path);
    let _ = fs::remove_file(&tmp);
    Ok(encoded.len())
}

/// Writes numbers, 7 bits at a time, and texts after their lengths.
struct Packer(Vec<u8>);

impl Packer {
    fn number(&mut self, mut n: usize) {
        while n > 0x7f {
            self.0.push(n as u8 | 0x80);
            n >>= 7;
        }
        self.0.push(n as u8);
    }

    fn text(&mut self, s: &str) {
        self.number(s.len());
        self.0.extend_from_slice(s.as_bytes());
    }

    fn list(&mut self, l: &[String]) {
        self.number(l.len());
        l.iter().for_each(|s| self.text(s));
    }
}

/// Reads that again. Everything is `None` if it doesn't fit.
struct Unpacker<'a>(&'a [u8]);

impl Unpacker<'_> {
    fn number(&mut self) -> Option<usize> {
        let mut n = 0;
        for shift in (0..usize::BITS).step_by(7) {
            let (&b, rest) = self.0.split_first()?;
            self.0 = rest;
            n |= usize::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Some(n);
            }
        }
        None
    }

    fn text(&mut self) -> Option<String> {
        let n = self.number()?;
        let (s, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        std::str::from_utf8(s).ok().map(String::from)
    }

    fn many<T>(&mut self, mut one: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        (0..self.number()?).map(|_| one(self)).collect()
    }

    fn files(&mut self) -> Option<HashMap<String, FileIndex>> {
        let all = self.many(|r| {
            let file = r.text()?;
            let (hash, rest) = r.0.split_at_checked(8)?;
            r.0 = rest;
            let content_hash = u64::from_le_bytes(hash.try_into().ok()?);
            let module_name = r.text().map(|m| Some(m).filter(|m| !m.is_empty()))?;
            let symbols = r.many(|r| {
                let (name, qualified) = (r.text()?, r.text()?);
                Some(CppSymbol {
                    qualified: if qualified.is_empty() { name.clone() } else { qualified },
                    name,
                    file: file.clone(),
                    kind: r.number()? as i64,
                    line: r.number()?,
                    col: r.number()?,
                    end_col: r.number()?,
                    body_end_line: r.number()?,
                    is_definition: r.number()? != 0,
                    signature: r.text()?,
                    doc: r.text()?,
                    base_types: r.many(Self::text)?,
                    params: r.many(Self::text)?,
                })
            })?;
            let includes = r.many(|r| {
                Some(IncludeRef {
                    line: r.number()?,
                    header: r.text()?,
                    is_system: r.number()? != 0,
                    resolved: r.text().map(|p| Some(p).filter(|p| !p.is_empty()))?,
                })
            })?;
            let module_imports = r.many(|r| {
                Some(ModuleImportRef { line: r.number()?, module_name: r.text()?, is_export: r.number()? != 0, resolved: None })
            })?;
            Some((file, FileIndex { content_hash, module_name, symbols, includes, module_imports }))
        })?;
        Some(all.into_iter().collect())
    }
}

pub fn path_key(p: &str) -> String {
    let n = normalize(&slashes(p));
    if cfg!(windows) { n.to_ascii_lowercase() } else { n }
}

/// A file as an editor has it.
#[derive(Clone)]
pub struct OpenFile {
    pub path: String,
    pub text: Arc<str>,
    pub hash: u64,
}

/// All open files of an editor, by `path_key`.
pub type Open = HashMap<String, OpenFile>;

impl OpenFile {
    pub fn new(path: &str, text: &Arc<str>) -> OpenFile {
        OpenFile { path: path.into(), text: text.clone(), hash: text_hash(text.as_bytes()) }
    }

    /// Whether the file on disk is the same.
    pub fn is_saved(&self) -> bool {
        file_hash(&self.path) == Some(self.hash)
    }
}

/// What a file depends on.
pub struct Uses {
    pub stamp: u64,
    /// Those of them that are open.
    pub open: Vec<String>,
}

/// How a line ends doesn't count, as some editors change that.
fn text_hash(text: &[u8]) -> u64 {
    if text.contains(&b'\r') {
        return khash64(&text.iter().copied().filter(|b| *b != b'\r').collect::<Vec<u8>>());
    }
    khash64(text)
}

/// The same of a file on disk, which is only read again if its size or time changed.
pub fn file_hash(path: &str) -> Option<u64> {
    type Known = HashMap<String, (u64, SystemTime, u64)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);
    let m = fs::metadata(path).ok().filter(|m| m.is_file())?;
    let (len, time) = (m.len(), m.modified().ok()?);
    if let Some((l, t, hash)) = KNOWN.lock().unwrap().get(path)
        && (*l, *t) == (len, time)
    {
        return Some(*hash);
    }
    let hash = text_hash(&fs::read(path).ok()?);
    // The time of one that was written just now may stay the same with the next change.
    if time.elapsed().is_ok_and(|t| t > Duration::from_millis(50)) {
        KNOWN.lock().unwrap().insert(path.into(), (len, time, hash));
    }
    Some(hash)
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
        timed("reading the compile commands", || self.load_compile_commands());
        let was_saved = timed("reading the index", || self.read_persisted_index().unwrap_or(false));

        let mut source_files = Vec::new();
        timed("finding sources", || collect_cpp_files(&self.root, &mut source_files));
        source_files.sort();
        source_files.dedup();

        // Reads all files, and keeps the text of those that changed.
        let known = &self.files;
        let threads = std::thread::available_parallelism().map_or(4, |p| p.get()).min(16);
        let changed = |f: &String| {
            let text = fs::read_to_string(f).ok()?;
            let h = khash64(text.as_bytes());
            (h == 0 || known.get(f).is_none_or(|k| k.content_hash != h)).then(|| (f.clone(), text, h))
        };
        let to_index: Vec<(String, String, u64)> = timed("looking for changes", || {
            std::thread::scope(|s| {
                let parts: Vec<_> = source_files
                    .chunks(source_files.len().div_ceil(threads).max(1))
                    .map(|part| s.spawn(move || part.iter().filter_map(changed).collect::<Vec<_>>()))
                    .collect();
                parts.into_iter().flat_map(|p| p.join().unwrap_or_default()).collect()
            })
        });
        let live_set: HashSet<&String> = source_files.iter().collect();
        let before = self.files.len();
        self.files.retain(|k, _| live_set.contains(k));
        let is_saved = was_saved && to_index.is_empty() && self.files.len() == before;
        stats.reindexed_files = to_index.len();
        stats.reused_files = source_files.len() - to_index.len();

        let inc_dirs = &self.all_include_dirs;
        let root = &self.root;
        let threads = std::thread::available_parallelism()
            .map_or(4, |p| p.get())
            .min(to_index.len().max(1))
            .min(16);

        let mut results: Vec<(String, FileIndex)> = Vec::with_capacity(to_index.len());
        let progress = crate::progress::ProgressTracker::new(
            to_index.len(),
            std::io::IsTerminal::is_terminal(&std::io::stdout()) && to_index.len() >= 32,
        );
        if to_index.len() <= 8 || threads <= 1 {
            for (f, text, h) in &to_index {
                let mut fi = index_cpp_text(f, text, inc_dirs, root);
                fi.content_hash = *h;
                results.push((f.clone(), fi));
            }
        } else {
            let chunk_size = (to_index.len() + threads - 1) / threads.max(1);
            let chunks: Vec<&[(String, String, u64)]> = to_index.chunks(chunk_size.max(1)).collect();
            let prog = &progress;
            let partial: Vec<Vec<(String, FileIndex)>> = std::thread::scope(|s| {
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|ch| {
                        s.spawn(move || {
                            prog.inc_active();
                            let mut local = Vec::with_capacity(ch.len());
                            for (f, text, h) in ch {
                                let mut fi = index_cpp_text(f, text, inc_dirs, root);
                                fi.content_hash = *h;
                                local.push((f.clone(), fi));
                                prog.record(false, false, false);
                                prog.maybe_paint(f);
                            }
                            prog.dec_active();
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
        progress.finish();

        for (f, idx) in results {
            self.files.insert(f, idx);
        }
        timed("making the maps", || self.rebuild_derived_maps());
        self.indexed = true;

        stats.total_files = self.files.len();
        stats.total_symbols = self.files.values().map(|f| f.symbols.len()).sum();
        stats.total_includes = self.files.values().map(|f| f.includes.len()).sum();
        stats.total_modules = self.module_map.len();
        stats.is_saved = is_saved;
        if persist && !is_saved {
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
            if let Some(m) = fi.provides() {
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
        for fi in self.files.values_mut() {
            Self::resolve_imports(&self.module_map, fi);
        }
    }

    /// Persists the workspace index to `.kaon/index.kidx` compressed with KCAS v3 (`KAON-DEEP`).
    pub fn save_persisted_index(&self) -> Result<(String, usize), String> {
        let path = self.index_file_path();
        let size = save_packed(&path, &self.pack())?;
        Ok((path, size))
    }

    /// All that is saved, before it's compressed, which takes much longer.
    pub fn pack(&self) -> Vec<u8> {
        let mut w = Packer(INDEX_MAGIC.to_vec());
        w.number(self.files.len());
        for (file, fi) in &self.files {
            w.text(file);
            w.0.extend_from_slice(&fi.content_hash.to_le_bytes());
            w.text(fi.module_name.as_deref().unwrap_or_default());
            w.number(fi.symbols.len());
            for s in &fi.symbols {
                w.text(&s.name);
                // Mostly the same.
                w.text(if s.qualified == s.name { "" } else { &s.qualified });
                for n in [s.kind as usize, s.line, s.col, s.end_col, s.body_end_line, usize::from(s.is_definition)] {
                    w.number(n);
                }
                w.text(&s.signature);
                w.text(&s.doc);
                w.list(&s.base_types);
                w.list(&s.params);
            }
            w.number(fi.includes.len());
            for i in &fi.includes {
                w.number(i.line);
                w.text(&i.header);
                w.number(usize::from(i.is_system));
                w.text(i.resolved.as_deref().unwrap_or_default());
            }
            w.number(fi.module_imports.len());
            for m in &fi.module_imports {
                w.number(m.line);
                w.text(&m.module_name);
                w.number(usize::from(m.is_export));
            }
        }
        w.0
    }

    /// Loads persisted `.kaon/index.kidx` into memory if present and valid.
    pub fn load_persisted_index(&mut self) -> Result<bool, String> {
        let found = self.read_persisted_index()?;
        if found {
            self.rebuild_derived_maps();
        }
        Ok(found)
    }

    /// The same without the maps that are made from it.
    fn read_persisted_index(&mut self) -> Result<bool, String> {
        let path = self.index_file_path();
        let Ok(bytes) = fs::read(&path) else { return Ok(false) };
        let raw = decode_kcas(&bytes)?;
        // One of an older version is made again.
        let Some(data) = raw.strip_prefix(INDEX_MAGIC) else { return Ok(false) };
        self.files = Unpacker(data).files().ok_or("the index is damaged")?;
        Ok(true)
    }

    /// Re-indexes a single file from its live editor buffer (milliseconds).
    pub fn update_file(&mut self, file: &str, text: &str) {
        let norm = normalize(&slashes(file));
        let mut idx = index_cpp_text(&norm, text, &self.all_include_dirs, &self.root);
        idx.content_hash = khash64(text.as_bytes());
        self.put_file(norm, idx);
    }

    /// Replaces what is known about one file, also in the maps, without looking at the others.
    pub fn put_file(&mut self, file: String, mut idx: FileIndex) {
        let old = self.files.remove(&file).unwrap_or_default();
        if old.module_name != idx.module_name || old.provides() != idx.provides() {
            // Others import it.
            self.files.insert(file, idx);
            self.rebuild_derived_maps();
            return;
        }
        for name in old.symbols.iter().map(|s| &s.name).collect::<HashSet<_>>() {
            if let Some(list) = self.by_name.get_mut(name) {
                list.retain(|(f, _)| *f != file);
                if list.is_empty() {
                    self.by_name.remove(name);
                }
            }
        }
        for (i, s) in idx.symbols.iter().enumerate() {
            self.by_name.entry(s.name.clone()).or_default().push((file.clone(), i));
        }
        let headers = |fi: &FileIndex| fi.includes.iter().filter_map(|i| i.resolved.as_deref().map(path_key)).collect();
        let (before, now): (HashSet<String>, HashSet<String>) = (headers(&old), headers(&idx));
        for h in before.difference(&now) {
            if let Some(list) = self.header_includers.get_mut(h) {
                list.retain(|f| *f != file);
                if list.is_empty() {
                    self.header_includers.remove(h);
                }
            }
        }
        for h in now.difference(&before) {
            let list = self.header_includers.entry(h.clone()).or_default();
            if let Err(i) = list.binary_search(&file) {
                list.insert(i, file.clone());
            }
        }
        Self::resolve_imports(&self.module_map, &mut idx);
        self.files.insert(file, idx);
    }

    fn resolve_imports(module_map: &HashMap<String, String>, fi: &mut FileIndex) {
        let own = fi.module_name.as_deref().and_then(|m| m.split(':').next()).unwrap_or("");
        for imp in &mut fi.module_imports {
            let lookup = match imp.module_name.strip_prefix(':') {
                Some(part) => format!("{own}:{part}"),
                None => imp.module_name.clone(),
            };
            imp.resolved = module_map.get(&lookup).cloned();
        }
    }

    /// Changes with the text of the files that `file` includes and imports, also through others, as it is on disk.
    pub fn dependency_stamp(&self, file: &str) -> u64 {
        self.uses(file, &Open::new()).stamp
    }

    /// The same with the text that open files have in an editor. It doesn't change when they are saved.
    /// Of files outside of the workspace, only those included directly from it count.
    pub fn uses(&self, file: &str, open: &Open) -> Uses {
        let first = normalize(&slashes(file));
        let mut seen: HashSet<String> = HashSet::from([first.clone()]);
        let mut todo = vec![first];
        let mut found: Vec<String> = Vec::new();
        let mut used = Vec::new();
        // What wasn't there when this was indexed may be now. Most of these are headers of the system, which are nowhere
        // here, so each name is only looked for once. Not with `is_file`, which remembers what folders had.
        let mut folders = crate::shadow::Folders::default();
        let mut elsewhere: HashMap<&str, Option<String>> = HashMap::new();
        while let Some(f) = todo.pop() {
            let Some(fi) = self.files.get(&f) else { continue };
            let includes = fi.includes.iter().filter_map(|i| {
                let place = |d: &str| normalize(&slashes(&join(d, &i.header)));
                if i.resolved.is_some() {
                    return i.resolved.clone();
                }
                if folders.has_file(dirname(&f), &i.header) {
                    return Some(place(dirname(&f)));
                }
                let search = || {
                    let mut dirs = self.all_include_dirs.iter().chain([&self.root]);
                    dirs.find(|d| folders.has_file(d, &i.header)).map(|d| place(d))
                };
                elsewhere.entry(&i.header).or_insert_with(search).clone()
            });
            let imports = fi.module_imports.iter().filter_map(|m| {
                m.resolved.clone().or_else(|| self.module_map.get(&m.module_name).cloned())
            });
            for dep in includes.chain(imports) {
                if seen.insert(dep.clone()) {
                    let k = path_key(&dep);
                    let hash = match open.get(&k) {
                        Some(o) => {
                            used.push(k);
                            Some(o.hash)
                        }
                        None => file_hash(&dep),
                    };
                    found.push(format!("{dep}\0{hash:?}\n"));
                    todo.push(dep);
                }
            }
        }
        found.sort();
        Uses { stamp: khash64(found.concat().as_bytes()), open: used }
    }

    /// Whether other files may change with this one.
    pub fn has_dependents(&self, file: &str) -> bool {
        self.header_includers.contains_key(&path_key(file))
            || self.files.get(&normalize(&slashes(file))).is_some_and(|f| f.provides().is_some())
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
                if b[i] == b'"' && !is_escaped(b, i) {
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

        // Auto-discover `compile_commands.json` in all immediate subdirectories (respecting nested kaon.toml boundaries)
        // and inside `build/<config>/compile_commands.json`.
        if let Ok(entries) = fs::read_dir(&self.root) {
            for e in entries.flatten() {
                if !e.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if matches!(name.as_str(), ".git" | ".kaon" | "target" | "node_modules") {
                    continue;
                }
                let sub = join(&self.root, &name);
                // Nested subproject boundary (kaon.toml)
                if is_file(&join(&sub, "kaon.toml")) {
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
        if b[i] == b'"' && !is_escaped(b, i) {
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
            if !matches!(name.as_str(), ".git" | ".kaon" | "build" | "builddir" | "target" | "node_modules" | ".cache") {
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
                    let col = find_ident(line, name).unwrap_or(0);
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
                    // `module m;` is in a file that implements m, and knows all that m declares.
                    if !is_export_line && !mname.contains(':') {
                        module_imports.push(ModuleImportRef {
                            line: line_idx,
                            module_name: mname.to_string(),
                            is_export: false,
                            resolved: None,
                        });
                    }
                }
                let col = find_ident(line, mname).unwrap_or(0);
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
                    let col = find_ident(line, name).unwrap_or(0);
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
                    let col = find_ident(line, short).unwrap_or(0);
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
            let col = find_ident(line, &name).unwrap_or(0);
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
                        let col = find_ident(line, name).unwrap_or(0);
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
            let col = find_ident(line, &name).unwrap_or(0);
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

fn is_escaped(b: &[u8], i: usize) -> bool {
    let mut bs = 0usize;
    let mut k = i;
    while k > 0 && b[k - 1] == b'\\' {
        bs += 1;
        k -= 1;
    }
    bs % 2 == 1
}

fn find_ident(line: &str, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    let b = line.as_bytes();
    let nlen = name.len();
    let mut from = 0;
    while let Some(rel) = line[from..].find(name) {
        let s = from + rel;
        let e = s + nlen;
        let left_ok = s == 0 || !is_ident_byte(b[s - 1]);
        let right_ok = e == b.len() || !is_ident_byte(b[e]);
        if left_ok && right_ok {
            return Some(s);
        }
        let step = line[s..].chars().next().map_or(1, char::len_utf8);
        from = s + step;
    }
    None
}

fn strip_line_comment(s: &str) -> &str {
    let b = s.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' && !is_escaped(b, i) {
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
        if b[i] == b'"' && !is_escaped(b, i) {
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

// ---------------------------------------------------------------------------
// Workspace Call-Graph Effect Analysis (`allocates`, `throws`, `locks`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionEffects {
    pub name: String,
    pub qualified: String,
    pub file: String,
    pub line: usize,
    pub allocates: bool,
    pub throws: bool,
    pub locks: bool,
    pub via: Vec<String>,
}

impl CppWorkspaceIndex {
    /// Transitively propagates `allocates`, `throws`, and `locks` across the workspace call graph,
    /// returning per-function effect summaries for all functions/methods defined in `file_path`.
    pub fn analyze_effects(&self, file_path: &str) -> Vec<FunctionEffects> {
        let norm_target = normalize(&slashes(file_path));
        let mut direct: HashMap<String, (bool, bool, bool)> = HashMap::new(); // fn_name -> (alloc, throw, lock)
        let mut callees: HashMap<String, Vec<String>> = HashMap::new();
        let mut defs_in_target: Vec<(String, String, usize)> = Vec::new();

        for (fpath, fidx) in &self.files {
            let Ok(text) = fs::read_to_string(fpath) else { continue };
            let lines: Vec<&str> = text.lines().collect();
            for sym in &fidx.symbols {
                if (sym.kind != SYM_FUNCTION && sym.kind != SYM_METHOD) || !sym.is_definition {
                    continue;
                }
                let end_ln = sym.body_end_line.min(lines.len().saturating_sub(1));
                if sym.line > end_ln {
                    continue;
                }
                let body = lines[sym.line..=end_ln].join("\n");
                let alloc = body.contains("new ")
                    || body.contains("new[")
                    || body.contains("malloc(")
                    || body.contains("calloc(")
                    || body.contains("realloc(")
                    || body.contains("make_unique")
                    || body.contains("make_shared")
                    || body.contains("memnew")
                    || body.contains("push_back(")
                    || body.contains("emplace_back(");
                let thrw = body.contains("throw ") || body.contains("throw;");
                let lck = body.contains("lock_guard")
                    || body.contains("unique_lock")
                    || body.contains("scoped_lock")
                    || body.contains(".lock(");

                let e = direct.entry(sym.name.clone()).or_insert((false, false, false));
                e.0 |= alloc;
                e.1 |= thrw;
                e.2 |= lck;

                // Extract identifier calls `ident(` in body
                let mut calls = Vec::new();
                let bytes = body.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                        let st = i;
                        while i < bytes.len() && is_ident_byte(bytes[i]) {
                            i += 1;
                        }
                        let ident = &body[st..i];
                        let mut k = i;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'(' && ident != sym.name {
                            if !matches!(ident, "if" | "for" | "while" | "switch" | "catch" | "return" | "sizeof") {
                                calls.push(ident.to_string());
                            }
                        }
                    } else {
                        i += 1;
                    }
                }
                calls.sort();
                calls.dedup();
                callees.entry(sym.name.clone()).or_default().extend(calls);

                if normalize(&slashes(fpath)) == norm_target {
                    defs_in_target.push((sym.name.clone(), sym.qualified.clone(), sym.line));
                }
            }
        }

        // Fixed-point transitive closure over workspace call graph
        let mut eff = direct.clone();
        let mut via_map: HashMap<String, Vec<String>> = HashMap::new();
        for _ in 0..16 {
            let mut changed = false;
            for (caller, kids) in &callees {
                let mut cur = eff.get(caller).copied().unwrap_or((false, false, false));
                for kid in kids {
                    if let Some(&ke) = eff.get(kid) {
                        let before = cur;
                        cur.0 |= ke.0;
                        cur.1 |= ke.1;
                        cur.2 |= ke.2;
                        if cur != before {
                            changed = true;
                            let v = via_map.entry(caller.clone()).or_default();
                            if !v.contains(kid) {
                                v.push(kid.clone());
                            }
                        }
                    }
                }
                eff.insert(caller.clone(), cur);
            }
            if !changed {
                break;
            }
        }

        defs_in_target.sort_by_key(|d| d.2);
        defs_in_target
            .into_iter()
            .map(|(name, qualified, line)| {
                let (allocates, throws, locks) = eff.get(&name).copied().unwrap_or((false, false, false));
                let via = via_map.get(&name).cloned().unwrap_or_default();
                FunctionEffects {
                    name,
                    qualified,
                    file: norm_target.clone(),
                    line,
                    allocates,
                    throws,
                    locks,
                    via,
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Semantic C++23 Public API Surface Diff
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiChange {
    pub symbol: String,
    pub old_sig: String,
    pub new_sig: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<ApiChange>,
    pub breaking: bool,
}

fn canonicalize_for_api_diff(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len() + 64);
    let mut i = 0;
    let mut parens = 0i32;
    while i < b.len() {
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            out.push(' ');
            continue;
        }
        if b[i] == b'"' || b[i] == b'\'' {
            let start = i;
            let q = b[i];
            i += 1;
            while i < b.len() {
                let c = b[i];
                i += 1;
                if c == b'\\' && i < b.len() {
                    i += 1;
                } else if c == q {
                    break;
                }
            }
            out.push_str(&src[start..i]);
            continue;
        }
        if b[i] == b'#' {
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            let start = i;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            out.push_str(&src[start..i]);
            out.push('\n');
            if i < b.len() {
                i += 1;
            }
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        let clen = ch.len_utf8();
        match ch {
            '(' => {
                parens += 1;
                out.push('(');
            }
            ')' => {
                parens = (parens - 1).max(0);
                out.push(')');
            }
            '{' | ';' if parens == 0 => {
                out.push(ch);
                out.push('\n');
            }
            '}' if parens == 0 => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('}');
                if i + 1 < b.len() && b[i + 1] != b';' {
                    out.push('\n');
                }
            }
            ':' if parens == 0 && (i + 1 >= b.len() || b[i + 1] != b':') => {
                out.push(':');
                let trimmed = out.trim_end();
                if trimmed.ends_with("public:") || trimmed.ends_with("protected:") || trimmed.ends_with("private:") {
                    out.push('\n');
                }
            }
            _ => out.push(ch),
        }
        i += clen;
    }
    out
}

/// Compares the semantic C++23 API surface of two header/module revisions, ignoring
/// comments, formatting, and function-body edits. Flags removed symbols or changed
/// signatures/inheritance as `breaking = true`.
pub fn diff_cpp_api_surface(old_src: &str, new_src: &str) -> ApiDiff {
    let extract = |src: &str| -> BTreeMap<String, String> {
        let canon = canonicalize_for_api_diff(src);
        let idx = index_cpp_text("api.hpp", &canon, &[], ".");
        let mut map = BTreeMap::new();
        for s in idx.symbols {
            if matches!(s.kind, SYM_CLASS | SYM_STRUCT | SYM_ENUM | SYM_FUNCTION | SYM_METHOD | SYM_MODULE) {
                let norm_sig: String = s.signature.split_whitespace().collect::<Vec<_>>().join(" ");
                let bases = if s.base_types.is_empty() {
                    String::new()
                } else {
                    format!(" : {}", s.base_types.join(", "))
                };
                map.insert(s.qualified, format!("{norm_sig}{bases}"));
            }
        }
        map
    };
    let old_map = extract(old_src);
    let new_map = extract(new_src);
    let mut diff = ApiDiff::default();
    for (k, v) in &new_map {
        match old_map.get(k) {
            None => diff.added.push(format!("{k}: {v}")),
            Some(ov) if ov != v => diff.changed.push(ApiChange {
                symbol: k.clone(),
                old_sig: ov.clone(),
                new_sig: v.clone(),
            }),
            _ => {}
        }
    }
    for (k, v) in &old_map {
        if !new_map.contains_key(k) {
            diff.removed.push(format!("{k}: {v}"));
        }
    }
    diff.breaking = !diff.removed.is_empty() || !diff.changed.is_empty();
    diff
}

// ---------------------------------------------------------------------------
// 24-bit Trigram Inverted Index (Sub-Millisecond Workspace Text Search)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct TrigramIndex {
    pub docs: Vec<String>,
    postings: HashMap<u32, Vec<u32>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrigramHit {
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub preview: String,
}

#[inline]
fn trigram_key(a: u8, b: u8, c: u8) -> u32 {
    ((a.to_ascii_lowercase() as u32) << 16)
        | ((b.to_ascii_lowercase() as u32) << 8)
        | (c.to_ascii_lowercase() as u32)
}

fn extract_unique_trigrams(bytes: &[u8]) -> Vec<u32> {
    if bytes.len() < 3 {
        return Vec::new();
    }
    let mut tris = Vec::with_capacity(bytes.len().min(4096));
    for w in bytes.windows(3) {
        tris.push(trigram_key(w[0], w[1], w[2]));
    }
    tris.sort_unstable();
    tris.dedup();
    tris
}

/// Galloping intersection of two strictly ascending `u32` posting lists.
fn intersect_sorted_u32(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(small.len());
    if small.is_empty() || large.is_empty() {
        return out;
    }
    // Use galloping binary search when size ratio is skewed (> 8x), otherwise two-pointer merge.
    if large.len() >= small.len().saturating_mul(8) {
        let mut lo = 0usize;
        for &target in small {
            if lo >= large.len() {
                break;
            }
            if large[lo] == target {
                out.push(target);
                lo += 1;
                continue;
            }
            if large[lo] > target {
                continue;
            }
            // Exponential gallop
            let mut step = 1usize;
            while lo + step < large.len() && large[lo + step] < target {
                lo += step;
                step <<= 1;
            }
            let hi = (lo + step + 1).min(large.len());
            match large[lo..hi].binary_search(&target) {
                Ok(idx) => {
                    out.push(target);
                    lo = lo + idx + 1;
                }
                Err(idx) => {
                    lo += idx;
                }
            }
        }
    } else {
        let (mut i, mut j) = (0usize, 0usize);
        while i < small.len() && j < large.len() {
            match small[i].cmp(&large[j]) {
                std::cmp::Ordering::Equal => {
                    out.push(small[i]);
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
            }
        }
    }
    out
}

impl TrigramIndex {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Indexes a document's UTF-8 text into the inverted trigram posting lists.
    #[allow(dead_code)]
    pub fn add_document(&mut self, path: &str, text: &str) {
        let doc_id = self.docs.len() as u32;
        self.docs.push(path.to_string());
        for tri in extract_unique_trigrams(text.as_bytes()) {
            self.postings.entry(tri).or_default().push(doc_id);
        }
    }

    /// Builds a trigram index over `(path, text)` pairs in parallel using bounded work-stealing.
    pub fn build_parallel(items: &[(String, String)]) -> Self {
        let per_doc = if items.len() >= 16 {
            crate::cas::parallel_map_bounded(items, |(_, txt)| extract_unique_trigrams(txt.as_bytes()))
        } else {
            items.iter().map(|(_, txt)| extract_unique_trigrams(txt.as_bytes())).collect()
        };
        let mut idx = TrigramIndex {
            docs: items.iter().map(|(p, _)| p.clone()).collect(),
            postings: HashMap::with_capacity(per_doc.len().saturating_mul(64).min(262_144)),
        };
        for (doc_id, tris) in per_doc.into_iter().enumerate() {
            let id = doc_id as u32;
            for tri in tris {
                idx.postings.entry(tri).or_default().push(id);
            }
        }
        idx
    }

    /// Persists the trigram index using delta-varint posting lists compressed with KCAS v3 Deep.
    pub fn save_kcas(&self, path: &str) -> Result<usize, String> {
        let mut p = Packer(Vec::with_capacity(self.docs.len() * 48 + self.postings.len() * 12));
        p.0.extend_from_slice(b"KTRI1\0\0\0");
        p.number(self.docs.len());
        for d in &self.docs {
            p.text(d);
        }
        p.number(self.postings.len());
        for (&tri, list) in &self.postings {
            p.0.extend_from_slice(&tri.to_le_bytes()[..3]);
            p.number(list.len());
            let mut prev = 0u32;
            for &doc_id in list {
                let delta = doc_id.saturating_sub(prev);
                p.number(delta as usize);
                prev = doc_id;
            }
        }
        save_packed(path, &p.0)
    }

    /// Loads a delta-varint KCAS v3 persisted trigram index.
    pub fn load_kcas(path: &str) -> Option<Self> {
        let enc = fs::read(path).ok()?;
        let raw = decode_kcas(&enc).ok()?;
        if raw.len() < 8 || &raw[0..8] != b"KTRI1\0\0\0" {
            return None;
        }
        let mut pos = 8usize;
        let read_num = |buf: &[u8], pos: &mut usize| -> Option<usize> {
            let mut val = 0usize;
            let mut shift = 0u32;
            loop {
                let b = *buf.get(*pos)?;
                *pos += 1;
                val |= ((b & 0x7f) as usize) << shift;
                if b & 0x80 == 0 {
                    return Some(val);
                }
                shift += 7;
                if shift > 56 {
                    return None;
                }
            }
        };
        let n_docs = read_num(&raw, &mut pos)?;
        let mut docs = Vec::with_capacity(n_docs.min(65536));
        for _ in 0..n_docs {
            let slen = read_num(&raw, &mut pos)?;
            let end = pos.checked_add(slen)?;
            let s = std::str::from_utf8(raw.get(pos..end)?).ok()?.to_string();
            pos = end;
            docs.push(s);
        }
        let n_post = read_num(&raw, &mut pos)?;
        let mut postings = HashMap::with_capacity(n_post.min(262_144));
        for _ in 0..n_post {
            if pos + 3 > raw.len() {
                return None;
            }
            let tri = (raw[pos] as u32) | ((raw[pos + 1] as u32) << 8) | ((raw[pos + 2] as u32) << 16);
            pos += 3;
            let plen = read_num(&raw, &mut pos)?;
            let mut list = Vec::with_capacity(plen.min(65536));
            let mut cur = 0u32;
            for _ in 0..plen {
                let delta = read_num(&raw, &mut pos)? as u32;
                cur = cur.saturating_add(delta);
                list.push(cur);
            }
            postings.insert(tri, list);
        }
        Some(TrigramIndex { docs, postings })
    }

    /// Returns candidate document paths that contain every trigram of `query`.
    /// For queries shorter than 3 bytes, returns all indexed documents.
    pub fn candidate_files(&self, query: &str) -> Vec<&str> {
        let q_tris = extract_unique_trigrams(query.as_bytes());
        if q_tris.is_empty() {
            return self.docs.iter().map(String::as_str).collect();
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(q_tris.len());
        for tri in q_tris {
            match self.postings.get(&tri) {
                Some(p) if !p.is_empty() => lists.push(p.as_slice()),
                _ => return Vec::new(),
            }
        }
        lists.sort_by_key(|l| l.len());
        let mut acc = lists[0].to_vec();
        for l in &lists[1..] {
            acc = intersect_sorted_u32(&acc, l);
            if acc.is_empty() {
                return Vec::new();
            }
        }
        acc.into_iter().filter_map(|id| self.docs.get(id as usize).map(String::as_str)).collect()
    }
}

// ---------------------------------------------------------------------------
// Tarjan SCC Include-Cycle Detector & Header Blast-Radius Analyzer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderCoupling {
    pub file: String,
    pub direct_includes: usize,
    pub direct_includers: usize,
    pub transitive_deps: usize,
    pub transitive_includers: usize,
    pub blast_score: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncludeArchReport {
    pub total_files: usize,
    pub total_edges: usize,
    /// Strongly connected components of size >= 2 (or self-include cycles), sorted deterministically.
    pub cycles: Vec<Vec<String>>,
    /// Top headers ranked by `blast_score = transitive_includers * max(1, transitive_deps)`.
    pub top_bottlenecks: Vec<HeaderCoupling>,
}

/// Runs Tarjan's Strongly Connected Components algorithm and transitive forward/backward
/// reachability over an arbitrary `#include` dependency adjacency map.
pub fn analyze_include_architecture_edges(edges: &BTreeMap<String, Vec<String>>) -> IncludeArchReport {
    let mut node_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut total_edges = 0usize;
    for (u, vs) in edges {
        node_set.insert(u.clone());
        for v in vs {
            node_set.insert(v.clone());
            total_edges += 1;
        }
    }
    let nodes: Vec<String> = node_set.into_iter().collect();
    let n = nodes.len();
    let id_of: HashMap<&str, usize> = nodes.iter().enumerate().map(|(i, s)| (s.as_str(), i)).collect();

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut rev: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut self_loops: Vec<usize> = Vec::new();
    for (u, vs) in edges {
        let ui = id_of[u.as_str()];
        for v in vs {
            let vi = id_of[v.as_str()];
            if ui == vi {
                self_loops.push(ui);
            }
            adj[ui].push(vi);
            rev[vi].push(ui);
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }
    for list in &mut rev {
        list.sort_unstable();
        list.dedup();
    }

    // Iterative Tarjan SCC to prevent stack overflow on deep include graphs.
    let mut index_counter = 0usize;
    let mut indices: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut cycles: Vec<Vec<String>> = Vec::new();

    for start in 0..n {
        if indices[start].is_some() {
            continue;
        }
        indices[start] = Some(index_counter);
        lowlink[start] = index_counter;
        index_counter += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((v, next_i)) = call_stack.last_mut() {
            let v = *v;
            if *next_i < adj[v].len() {
                let w = adj[v][*next_i];
                *next_i += 1;
                if indices[w].is_none() {
                    indices[w] = Some(index_counter);
                    lowlink[w] = index_counter;
                    index_counter += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w].unwrap());
                }
            } else {
                call_stack.pop();
                if let Some((parent, _)) = call_stack.last() {
                    lowlink[*parent] = lowlink[*parent].min(lowlink[v]);
                }
                if lowlink[v] == indices[v].unwrap() {
                    let mut scc = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if scc.len() >= 2 {
                        let mut names: Vec<String> = scc.into_iter().map(|id| nodes[id].clone()).collect();
                        names.sort();
                        cycles.push(names);
                    }
                }
            }
        }
    }
    self_loops.sort_unstable();
    self_loops.dedup();
    for sl in self_loops {
        let name = nodes[sl].clone();
        if !cycles.iter().any(|c| c.contains(&name)) {
            cycles.push(vec![name]);
        }
    }
    cycles.sort();

    // Compute transitive forward & backward reachability counts per node.
    let bfs_count = |graph: &[Vec<usize>], start: usize| -> usize {
        let mut seen = vec![false; n];
        let mut q = std::collections::VecDeque::new();
        seen[start] = true;
        q.push_back(start);
        let mut count = 0usize;
        while let Some(u) = q.pop_front() {
            for &w in &graph[u] {
                if !seen[w] {
                    seen[w] = true;
                    count += 1;
                    q.push_back(w);
                }
            }
        }
        count
    };

    let mut bottlenecks: Vec<HeaderCoupling> = (0..n)
        .map(|i| {
            let td = bfs_count(&adj, i);
            let ti = bfs_count(&rev, i);
            HeaderCoupling {
                file: nodes[i].clone(),
                direct_includes: adj[i].len(),
                direct_includers: rev[i].len(),
                transitive_deps: td,
                transitive_includers: ti,
                blast_score: ti.saturating_mul(td.max(1)),
            }
        })
        .filter(|h| h.direct_includers > 0 || h.direct_includes > 0)
        .collect();

    bottlenecks.sort_by(|a, b| {
        b.blast_score
            .cmp(&a.blast_score)
            .then_with(|| b.transitive_includers.cmp(&a.transitive_includers))
            .then_with(|| a.file.cmp(&b.file))
    });
    bottlenecks.truncate(25);

    IncludeArchReport {
        total_files: n,
        total_edges,
        cycles,
        top_bottlenecks: bottlenecks,
    }
}

impl CppWorkspaceIndex {
    /// Performs workspace-wide case-insensitive text search accelerated by a parallel-built
    /// KCAS-v3-cached 24-bit Trigram inverted index + galloping intersection + zero-alloc SIMD verification.
    pub fn search_text_trigram(&self, query: &str, max_matches: usize) -> Vec<TrigramHit> {
        if query.is_empty() || max_matches == 0 {
            return Vec::new();
        }
        let mut paths: Vec<String> = self.files.keys().cloned().collect();
        paths.sort();
        let mut fp = String::new();
        for p in &paths {
            let h = self.files.get(p).map_or(0, |f| f.content_hash);
            fp.push_str(&format!("{p}:{h:016x}\n"));
        }
        let cache_key = khash64(fp.as_bytes());
        let cache_path = join(&join(&self.root, ".kaon"), &format!("trigrams_{cache_key:016x}.kidx"));
        let tri = if let Some(cached) = TrigramIndex::load_kcas(&cache_path) {
            cached
        } else {
            let loaded: Vec<(String, String)> = if paths.len() >= 16 {
                crate::cas::parallel_map_bounded(&paths, |p| fs::read_to_string(p).ok().map(|t| (p.clone(), t)))
                    .into_iter()
                    .flatten()
                    .collect()
            } else {
                paths.iter().filter_map(|p| fs::read_to_string(p).ok().map(|t| (p.clone(), t))).collect()
            };
            let built = TrigramIndex::build_parallel(&loaded);
            if !self.root.is_empty() && Path::new(&self.root).is_dir() {
                let _ = built.save_kcas(&cache_path);
            }
            built
        };
        let needle_lower = query.to_ascii_lowercase();
        let needle_bytes = needle_lower.as_bytes();
        let mut hits = Vec::new();
        for cand in tri.candidate_files(query) {
            let Ok(txt) = fs::read_to_string(cand) else { continue };
            for (li, line) in txt.lines().enumerate() {
                if let Some(col) = crate::simd::find_icase_simd(line.as_bytes(), needle_bytes) {
                    hits.push(TrigramHit {
                        file: cand.to_string(),
                        line: li + 1,
                        col: col + 1,
                        preview: line.trim().chars().take(160).collect(),
                    });
                    if hits.len() >= max_matches {
                        return hits;
                    }
                }
            }
        }
        hits
    }

    /// Analyzes the workspace's resolved `#include` graph with Tarjan's SCC cycle detector
    /// and transitive header blast-radius ranking.
    pub fn analyze_include_architecture(&self) -> IncludeArchReport {
        let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (file, fi) in &self.files {
            let targets: Vec<String> = fi
                .includes
                .iter()
                .filter_map(|inc| inc.resolved.clone())
                .collect();
            edges.insert(file.clone(), targets);
        }
        analyze_include_architecture_edges(&edges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigram_index_and_tarjan_include_architecture() {
        let docs = vec![
            ("src/math.hpp".to_string(), "inline float fast_inv_sqrt(float x) { return x; }".to_string()),
            ("src/render.cpp".to_string(), "void draw_frame() { fast_inv_sqrt(4.0f); }".to_string()),
            ("src/audio.cpp".to_string(), "void mix_channels() {}".to_string()),
        ];
        let tri = TrigramIndex::build_parallel(&docs);
        let cands = tri.candidate_files("FAST_INV_SQRT");
        assert_eq!(cands, vec!["src/math.hpp", "src/render.cpp"]);
        assert!(tri.candidate_files("nonexistent_symbol").is_empty());

        // Verify KCAS v3 delta-varint disk persistence roundtrip
        let tmp_idx = slashes(&std::env::temp_dir().join(format!("kaon-ktri-{}.kidx", std::process::id())).to_string_lossy());
        let bytes_written = tri.save_kcas(&tmp_idx).unwrap();
        assert!(bytes_written > 0);
        let reloaded = TrigramIndex::load_kcas(&tmp_idx).unwrap();
        assert_eq!(reloaded.candidate_files("FAST_INV_SQRT"), vec!["src/math.hpp", "src/render.cpp"]);
        let _ = fs::remove_file(&tmp_idx);

        let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        edges.insert("a.hpp".into(), vec!["b.hpp".into()]);
        edges.insert("b.hpp".into(), vec!["c.hpp".into()]);
        edges.insert("c.hpp".into(), vec!["a.hpp".into(), "base.hpp".into()]);
        edges.insert("main.cpp".into(), vec!["a.hpp".into(), "base.hpp".into()]);
        edges.insert("base.hpp".into(), vec![]);

        let rep = analyze_include_architecture_edges(&edges);
        assert_eq!(rep.cycles, vec![vec!["a.hpp".to_string(), "b.hpp".to_string(), "c.hpp".to_string()]]);
        assert!(!rep.top_bottlenecks.is_empty());
        // base.hpp is transitively included by main.cpp, a.hpp, b.hpp, c.hpp (4 includers)
        let base = rep.top_bottlenecks.iter().find(|h| h.file == "base.hpp").unwrap();
        assert_eq!(base.transitive_includers, 4);
    }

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
    fn a_saved_index_is_the_same() {
        let dir = normalize(&slashes(&std::env::temp_dir().join(format!("kaon-saved-{}", std::process::id())).to_string_lossy()));
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        fs::write(join(&dir, "a.h"), "namespace n {\n/// Año.\nstruct A : public B, C { int f(int one, char* two); };\n}\n#define M 1\n").unwrap();
        fs::write(join(&dir, "m.cppm"), "export module m;\n#include \"a.h\"\n#include <vector>\nexport import x;\nint g() { return 1; }\n").unwrap();
        let mut ws = CppWorkspaceIndex::new(&dir);
        assert_eq!(ws.index_workspace_resumable(true).reindexed_files, 2);
        let show = |ws: &CppWorkspaceIndex| {
            let mut v: Vec<_> = ws.files.iter().map(|(f, i)| format!("{f}: {i:?}")).collect();
            v.sort();
            v
        };
        let mut again = CppWorkspaceIndex::new(&dir);
        assert!(again.load_persisted_index().unwrap());
        assert_eq!(show(&ws), show(&again));
        let stats = again.index_workspace_resumable(true);
        assert_eq!((stats.reindexed_files, stats.reused_files), (0, 2));
        // One that is cut, or of an older version, is made again.
        let raw = decode_kcas(&fs::read(ws.index_file_path()).unwrap()).unwrap();
        for end in 0..raw.len() - INDEX_MAGIC.len() {
            assert!(Unpacker(&raw[INDEX_MAGIC.len()..][..end]).files().is_none(), "{end}");
        }
        fs::write(ws.index_file_path(), encode_kcas_profile(b"{\"v\": 1}", CompressionProfile::Deep)).unwrap();
        assert_eq!(CppWorkspaceIndex::new(&dir).index_workspace_resumable(true).reindexed_files, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Updating one file gives the same as building all maps again.
    #[test]
    fn an_edit_changes_the_maps_as_a_rebuild() {
        let dir = normalize(&slashes(&std::env::temp_dir().join(format!("kaon-maps-{}", std::process::id())).to_string_lossy()));
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        for h in ["a.h", "b.h"] {
            fs::write(join(&dir, h), "int in_header();\n").unwrap();
        }
        let mut ws = CppWorkspaceIndex::new(&dir);
        for (file, text) in [
            ("m.cppm", "export module m;\nexport int f();\n"),
            ("one.cpp", "#include \"a.h\"\nimport m;\nint f() { return 1; }\nint g() { return 1; }\n"),
            ("two.cpp", "#include \"a.h\"\n#include \"b.h\"\nint f();\nint h();\n"),
            ("one.cpp", "#include \"b.h\"\nimport m;\nint g() { return 1; }\nint h() { return 1; }\nint h(int);\n"),
            ("two.cpp", "int only;\n"),
            ("two.cpp", "module m;\nint own;\n"),
            ("m.cppm", "export module n;\n"),
            ("one.cpp", ""),
            ("two.cpp", "export module m;\n"),
            ("two.cpp", "module m;\n"),
        ] {
            ws.update_file(&join(&dir, file), text);
            let show = |ws: &CppWorkspaceIndex| {
                let mut names: Vec<_> = ws.by_name.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                names.iter_mut().for_each(|(_, v)| v.sort());
                names.sort();
                let headers: BTreeMap<_, _> = ws.header_includers.clone().into_iter().collect();
                let mut imports: Vec<_> =
                    ws.files.iter().flat_map(|(f, i)| i.module_imports.iter().map(|m| (f.clone(), m.resolved.clone()))).collect();
                imports.sort();
                (names, headers, ws.module_map.clone(), imports)
            };
            let now = show(&ws);
            ws.rebuild_derived_maps();
            assert_eq!(now, show(&ws), "{file}: {text}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inheritance_and_call_graph_effects() {
        let dir = normalize(&slashes(&std::env::temp_dir().join(format!("kaon-eff-{}", std::process::id())).to_string_lossy()));
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        let hdr = join(&dir, "entity.hpp");
        fs::write(
            &hdr,
            "class Entity : public Transformable {};\nclass Asset : public RefCounted {};\n",
        )
        .unwrap();
        let cpp = join(&dir, "sim.cpp");
        fs::write(
            &cpp,
            "\
void leaf_alloc() { auto p = std::make_unique<int>(1); }
void leaf_lock() { std::lock_guard<std::mutex> g(m); }
void mid_step() { leaf_alloc(); leaf_lock(); }
void outer_tick() { mid_step(); }
int pure_add(int a, int b) { return a + b; }
",
        )
        .unwrap();
        let mut ws = CppWorkspaceIndex::new(&dir);
        ws.index_workspace();
        let fidx = ws.files.get(&hdr).expect("entity.hpp indexed");
        let asset = fidx.symbols.iter().find(|s| s.name == "Asset").expect("Asset");
        assert!(asset.base_types.iter().any(|b| b == "RefCounted"), "base_types: {:?}", asset.base_types);

        let effects = ws.analyze_effects(&cpp);
        let outer = effects.iter().find(|e| e.name == "outer_tick").expect("outer_tick");
        assert!(outer.allocates && outer.locks && !outer.throws, "outer: {:?}", outer);
        assert!(outer.via.iter().any(|v| v == "mid_step"), "via: {:?}", outer.via);
        let pure = effects.iter().find(|e| e.name == "pure_add").expect("pure_add");
        assert!(!pure.allocates && !pure.locks && !pure.throws);

        // Semantic API surface diff: formatting/body edits are non-breaking; signature changes are breaking.
        let v1 = "class Engine { public: int tick(float dt) { return 1; } };\n";
        let v1_fmt = "// comment\nclass   Engine {\npublic:\n  int tick(float dt) { return 999; }\n};\n";
        let v2_break = "class Engine { public: int tick(double dt) { return 1; } };\n";
        let d_same = diff_cpp_api_surface(v1, v1_fmt);
        assert!(
            !d_same.breaking && d_same.added.is_empty() && d_same.removed.is_empty() && d_same.changed.is_empty(),
            "d_same: {:?}",
            d_same
        );
        let d_break = diff_cpp_api_surface(v1, v2_break);
        assert!(d_break.breaking && d_break.changed.len() == 1, "d_break: {:?}", d_break);
        let _ = fs::remove_dir_all(&dir);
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
        let third = stamp();
        assert_ne!(third, second);

        // Text that isn't saved counts as if it was. How lines end doesn't.
        let open = |f: &str, t: &str| Open::from([(path_key(&join(&dir, f)), OpenFile::new(&join(&dir, f), &t.into()))]);
        let with = |o: &Open| ws.uses(&join(&dir, "a.cpp"), o);
        assert_eq!(with(&open("b.h", "int bb;\r\n")).stamp, third);
        assert_eq!(with(&open("other.h", "int no;\n")).stamp, third);
        assert!(with(&open("other.h", "int no;\n")).open.is_empty());
        let new = open("b.h", "int new_one;\n");
        assert!(with(&new).open == [path_key(&join(&dir, "b.h"))] && !new.values().all(OpenFile::is_saved));
        let stamp_before = with(&new).stamp;
        write("b.h", "int new_one;\n");
        assert!(stamp() == stamp_before && stamp_before != third && new.values().all(OpenFile::is_saved));
        assert!(ws.has_dependents(&join(&dir, "b.h")) && !ws.has_dependents(&join(&dir, "a.cpp")));

        // A file that implements a module depends on it, and isn't taken for it.
        write("m.cppm", "export module m;\nexport int f();\n");
        write("impl.cpp", "module m;\nint f() { return 1; }\n");
        ws.index_workspace();
        assert_eq!(ws.module_map.get("m"), Some(&join(&dir, "m.cppm")));
        let before = ws.dependency_stamp(&join(&dir, "impl.cpp"));
        write("m.cppm", "export module m;\nexport long f();\n");
        assert_ne!(ws.dependency_stamp(&join(&dir, "impl.cpp")), before);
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
