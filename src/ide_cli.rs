//! Commands to query a C++ project, and the modules that a check needs.
//!
//! Commands:
//! - `kaon index [stats] [--workspace DIR] [--json]`       — Resumable KCAS-v3 persisted disk index
//! - `kaon query <symbols|references|callgraph|includers|modules> [NAME] [--workspace DIR] [--json]`
//! - `kaon refactor rename <OLD> <NEW> [SOURCE_DIR] [--apply] [--json]`
//! - `kaon lint [--workspace DIR] [-j N] [--checks LIST] [--fix]`
//! - `kaon modularize <FILE> [--module NAME] [--out DIR] [--dry-run]`
//! - `kaon inspect <hover|symbols|references|tokens|inlay|links|modules> <FILE> [LINE:COL] [--workspace DIR]`
//! - `kaon command <FILE> [--workspace DIR] [--json]`
//! - `kaon scan [DIR] [--json]`

use crate::cas::khash64;
use crate::clang_sema::{ClangToolchain, clang_cmd};
use crate::cpp_index::{
    CppWorkspaceIndex, Open, SYM_CLASS, SYM_ENUM, SYM_FUNCTION, SYM_INTERFACE, SYM_METHOD, SYM_MODULE, SYM_NAMESPACE,
    SYM_STRUCT, file_hash, path_key,
};
use crate::cpp_modules;
use crate::json::Value as Json;
use crate::live::{self, CheckCmd, Overlay, Stop};
use crate::paint;
use crate::util::{absolute, join, mkdir, normalize, slashes, which};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Finds workspace root by walking upward for `kaon.toml`, `kaon.build`,
/// `compile_commands.json`, or `.git`.
pub fn detect_workspace(explicit: Option<&str>) -> String {
    if let Some(w) = explicit {
        return normalize(&slashes(&absolute(w)));
    }
    let cwd = std::env::current_dir()
        .map(|p| normalize(&slashes(&p.to_string_lossy())))
        .unwrap_or_else(|_| ".".into());
    let mut cur = Path::new(&cwd);
    loop {
        let s = normalize(&slashes(&cur.to_string_lossy()));
        for marker in ["kaon.toml", "kaon.build", "meson.build", "CMakeLists.txt", "compile_commands.json", ".git"] {
            if Path::new(&join(&s, marker)).exists() {
                return s;
            }
        }
        if let Some(parent) = cur.parent() {
            if parent == cur {
                break;
            }
            cur = parent;
        } else {
            break;
        }
    }
    cwd
}

fn load_workspace(workspace: &str, persist: bool) -> (CppWorkspaceIndex, crate::cpp_index::IndexStats) {
    let mut ws = CppWorkspaceIndex::new(workspace);
    let stats = ws.index_workspace_resumable(persist);
    (ws, stats)
}

fn sym_kind_name(k: i64) -> &'static str {
    match k {
        SYM_MODULE => "module",
        SYM_NAMESPACE => "namespace",
        SYM_CLASS => "class",
        SYM_METHOD => "method",
        SYM_ENUM => "enum",
        SYM_INTERFACE => "concept",
        SYM_FUNCTION => "function",
        SYM_STRUCT => "struct",
        _ => "symbol",
    }
}

// ---------------------------------------------------------------------------
// The modules that a file imports
// ---------------------------------------------------------------------------

/// The modules of the workspace that a file imports, also through others, to be compiled in this order. It has all that
/// is needed for that, so that nobody waits for the index in the meantime.
pub struct ModulePlan {
    dir: String,
    steps: Vec<ModuleStep>,
}

struct ModuleStep {
    name: String,
    file: String,
    cmd: CheckCmd,
    /// Changes with its text, how it's compiled, and all that it uses.
    key: u64,
}

/// `None` if the file imports nothing from the workspace.
pub fn module_plan(ws: &CppWorkspaceIndex, file: &str, open: &Open) -> Option<ModulePlan> {
    fn visit(ws: &CppWorkspaceIndex, f: &str, open: &Open, seen: &mut HashSet<String>, steps: &mut Vec<ModuleStep>) {
        let Some(fi) = ws.files.get(f) else { return };
        for file in fi.module_imports.iter().filter_map(|i| i.resolved.as_ref()) {
            if !seen.insert(file.clone()) {
                continue;
            }
            visit(ws, file, open, seen, steps);
            let own = open.get(&path_key(file)).map(|o| o.hash).or_else(|| file_hash(file));
            let (Some(hash), Some(imported)) = (own, ws.files.get(file)) else { continue };
            let (Some(name), Some(mut cmd)) = (imported.provides(), clang_cmd(ws, file)) else { continue };
            cmd.args.extend(ws.all_include_dirs.iter().map(|d| format!("-I{d}")));
            let mut key = format!("{file}\0{hash:x}\0{:x}\0{cmd:?}", ws.uses(file, open).stamp);
            key.push_str(&ClangToolchain::discover().version);
            for i in &imported.module_imports {
                let before = steps.iter().find(|s| Some(&s.file) == i.resolved.as_ref());
                key.push_str(&format!("\0{:x}", before.map_or(0, |s| s.key)));
            }
            steps.push(ModuleStep { name: name.clone(), file: file.clone(), cmd, key: khash64(key.as_bytes()) });
        }
    }
    let file = normalize(&slashes(file));
    let (mut seen, mut steps) = (HashSet::from([file.clone()]), Vec::new());
    visit(ws, &file, open, &mut seen, &mut steps);
    let dir = join(&join(&ws.root, ".kaon"), "pcm");
    (!steps.is_empty()).then_some(ModulePlan { dir, steps })
}

impl ModulePlan {
    /// Compiles what isn't there yet. Returns the names and the files of the modules, except for those with errors.
    pub fn build(&self, overlay: Option<&Overlay>, stop: &Stop) -> Vec<(String, String)> {
        // Those with errors aren't tried again before something changes.
        static FAILED: Mutex<Vec<u64>> = Mutex::new(Vec::new());
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let _ = mkdir(&self.dir);
        let mut built = Vec::new();
        for s in &self.steps {
            let start = format!("{}-", s.name.replace(':', "-"));
            let pcm = join(&self.dir, &format!("{start}{:016x}.pcm", s.key));
            if !Path::new(&pcm).is_file() {
                if stop.headers.load(Ordering::Relaxed) || FAILED.lock().unwrap().contains(&s.key) {
                    continue;
                }
                let mut cmd = s.cmd.clone();
                cmd.add_modules(&built);
                if let Some(o) = overlay {
                    cmd.add_copies(o);
                }
                // Others may be doing the same.
                let tmp = format!("{pcm}.{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
                let mut c = cmd.command();
                c.args(["-x", "c++-module", "--precompile", &s.file, "-o", &tmp]);
                let done = live::timed("compiling a module", || live::output_of(&mut c, &stop.headers));
                if done.is_some() && !Path::new(&tmp).is_file() {
                    let mut failed = FAILED.lock().unwrap();
                    failed.push(s.key);
                    if failed.len() > 1000 {
                        failed.remove(0);
                    }
                }
                let _ = done.is_some() && fs::rename(&tmp, &pcm).is_ok();
                let _ = fs::remove_file(&tmp);
                self.forget_old(&start);
            }
            if Path::new(&pcm).is_file() {
                built.push((s.name.clone(), pcm));
            }
        }
        built
    }

    /// Keeps the last versions of a module, and all that may be in use.
    fn forget_old(&self, start: &str) {
        let mut found: Vec<_> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().strip_prefix(start).is_some_and(|r| r.find('.') == Some(16)))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        found.sort();
        found.reverse();
        for (time, path) in found.into_iter().skip(4) {
            if time.elapsed().is_ok_and(|t| t > Duration::from_secs(600)) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// `kaon index [stats] [--workspace DIR] [--json]`
// ---------------------------------------------------------------------------

pub fn index_cmd(args: &[String]) -> Result<u8, String> {
    let mut workspace_arg: Option<String> = None;
    let mut show_stats = false;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "stats" => show_stats = true,
            "--json" => as_json = true,
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            a if a.starts_with("--workspace=") => {
                workspace_arg = Some(a.trim_start_matches("--workspace=").to_string());
            }
            a if !a.starts_with('-') && workspace_arg.is_none() => workspace_arg = Some(a.to_string()),
            other => return Err(format!("unknown index option `{other}`")),
        }
        i += 1;
    }

    let root = detect_workspace(workspace_arg.as_deref());
    let t0 = Instant::now();
    let (ws, stats) = if show_stats {
        let mut w = CppWorkspaceIndex::new(&root);
        w.load_compile_commands();
        let loaded = w.load_persisted_index().unwrap_or(false);
        let mut st = crate::cpp_index::IndexStats {
            index_path: w.index_file_path(),
            total_files: w.files.len(),
            total_symbols: w.files.values().map(|f| f.symbols.len()).sum(),
            total_includes: w.files.values().map(|f| f.includes.len()).sum(),
            total_modules: w.module_map.len(),
            persisted_bytes: fs::metadata(w.index_file_path()).map_or(0, |m| m.len() as usize),
            ..Default::default()
        };
        if !loaded {
            st = w.index_workspace_resumable(true);
        }
        (w, st)
    } else {
        load_workspace(&root, true)
    };
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        let j = json!({
            "workspace": root,
            "index_path": stats.index_path,
            "files": stats.total_files,
            "reused_files": stats.reused_files,
            "reindexed_files": stats.reindexed_files,
            "symbols": stats.total_symbols,
            "includes": stats.total_includes,
            "modules": stats.total_modules,
            "build_configs": ws.build_configs.keys().cloned().collect::<Vec<_>>(),
            "persisted_bytes": stats.persisted_bytes,
            "elapsed_ms": (elapsed_ms * 10.0).round() / 10.0
        });
        println!("{j:#}");
        return Ok(0);
    }

    println!("{} Index for `{root}` ({elapsed_ms:.1} ms):", paint("OK:", 32));
    println!(
        "  Files: {} (reused {}, reindexed {}) | Symbols: {} | Includes: {} | Modules: {}",
        stats.total_files,
        stats.reused_files,
        stats.reindexed_files,
        stats.total_symbols,
        stats.total_includes,
        stats.total_modules
    );
    println!(
        "  Persisted: `{}` ({:.1} KiB, KCAS v3) | Build configs: {}",
        stats.index_path,
        stats.persisted_bytes as f64 / 1024.0,
        if ws.build_configs.is_empty() {
            "(none)".to_string()
        } else {
            ws.build_configs.keys().cloned().collect::<Vec<_>>().join(", ")
        }
    );
    Ok(0)
}

// ---------------------------------------------------------------------------
// `kaon query <symbols|references|callgraph|includers|modules> [NAME]`
// ---------------------------------------------------------------------------

pub fn query_cmd(args: &[String]) -> Result<u8, String> {
    let op = args.first().map(String::as_str).ok_or(
        "usage: kaon query <symbols|references|callgraph|includers|modules|search> [NAME|TEXT] [--workspace DIR] [--json]",
    )?;
    let mut target: Option<String> = None;
    let mut workspace_arg: Option<String> = None;
    let mut as_json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            a if a.starts_with("--workspace=") => {
                workspace_arg = Some(a.trim_start_matches("--workspace=").to_string());
            }
            a if !a.starts_with('-') && target.is_none() => target = Some(a.to_string()),
            other => return Err(format!("unknown query option `{other}`")),
        }
        i += 1;
    }

    let root = detect_workspace(workspace_arg.as_deref());
    let (ws, _) = load_workspace(&root, false);
    let live = HashMap::new();

    match op {
        "symbols" => {
            let q = target.as_deref().unwrap_or("");
            let matches = ws.search_symbols(q, 500);
            if as_json {
                let arr: Vec<Json> = matches
                    .iter()
                    .map(|s| json!({"name": s.name, "qualified": s.qualified, "kind": sym_kind_name(s.kind), "file": s.file, "line": s.line + 1, "signature": s.signature}))
                    .collect();
                println!("{:#}", Json::Array(arr));
            } else {
                for s in &matches {
                    println!("{}:{}: [{}] {} — {}", s.file, s.line + 1, sym_kind_name(s.kind), s.qualified, s.signature);
                }
                println!("{} {} symbol(s)", paint("OK:", 32), matches.len());
            }
            Ok(0)
        }
        "references" => {
            let name = target.as_deref().ok_or("query references needs a symbol name")?;
            let refs = ws.find_references(name, &live);
            if as_json {
                let arr: Vec<Json> = refs
                    .iter()
                    .map(|(f, l, c, ec)| json!({"file": f, "line": l + 1, "col": c + 1, "end_col": ec + 1}))
                    .collect();
                println!("{:#}", Json::Array(arr));
            } else {
                for (f, l, c, _) in &refs {
                    println!("{f}:{}:{}", l + 1, c + 1);
                }
                println!("{} {} reference(s) to `{name}`", paint("OK:", 32), refs.len());
            }
            Ok(0)
        }
        "callgraph" => {
            let name = target.as_deref().ok_or("query callgraph needs a function name")?;
            let incoming = ws.find_incoming_calls(name, &live);
            let outgoing: Vec<_> = ws
                .find_definitions(name, "")
                .into_iter()
                .next()
                .map(|def| ws.find_outgoing_calls(def, &live))
                .unwrap_or_default();
            if as_json {
                let j = json!({
                    "symbol": name,
                    "callers": incoming.iter().map(|(s, l, _, _)| json!({"name": s.qualified, "file": s.file, "line": l + 1})).collect::<Vec<_>>(),
                    "callees": outgoing.iter().map(|(s, l, _, _)| json!({"name": s.qualified, "file": s.file, "line": l + 1})).collect::<Vec<_>>(),
                });
                println!("{j:#}");
            } else {
                println!("Callers of `{name}` ({}):", incoming.len());
                for (s, l, _, _) in &incoming {
                    println!("  <- {} ({}:{})", s.qualified, s.file, l + 1);
                }
                println!("Callees of `{name}` ({}):", outgoing.len());
                for (s, l, _, _) in &outgoing {
                    println!("  -> {} ({}:{})", s.qualified, s.file, l + 1);
                }
            }
            Ok(0)
        }
        "includers" => {
            let hdr = target.as_deref().ok_or("query includers needs a header path")?;
            let full = if Path::new(hdr).is_absolute() {
                normalize(&slashes(hdr))
            } else {
                normalize(&slashes(&join(&root, hdr)))
            };
            let ctxs = ws.header_contexts_for(&full);
            if as_json {
                println!("{:#}", json!({"header": full, "includers": ctxs}));
            } else {
                for tu in &ctxs {
                    println!("  {tu}");
                }
                println!("{} {} includer(s) for `{full}`", paint("OK:", 32), ctxs.len());
            }
            Ok(0)
        }
        "modules" => {
            let mut mods: BTreeMap<String, Json> = BTreeMap::new();
            for (m, f) in &ws.module_map {
                let imports: Vec<String> = ws
                    .files
                    .get(f)
                    .map(|fi| fi.module_imports.iter().map(|i| i.module_name.clone()).collect())
                    .unwrap_or_default();
                mods.insert(m.clone(), json!({"file": f, "imports": imports}));
            }
            if as_json {
                println!("{:#}", json!({"modules": mods}));
            } else {
                for (m, info) in &mods {
                    println!("  module {m} -> {}", info["file"].as_str().unwrap_or_default());
                }
                println!("{} {} C++20/23 module(s)", paint("OK:", 32), mods.len());
            }
            Ok(0)
        }
        "search" => {
            let needle = target.as_deref().ok_or("query search needs a text pattern")?;
            let hits = ws.search_text_trigram(needle, 200);
            if as_json {
                let arr: Vec<Json> = hits
                    .iter()
                    .map(|h| json!({"file": h.file, "line": h.line, "col": h.col, "preview": h.preview}))
                    .collect();
                println!("{:#}", Json::Array(arr));
            } else {
                for h in &hits {
                    println!("{}:{}:{}: {}", h.file, h.line, h.col, h.preview);
                }
                println!("{} {} trigram-indexed match(es) for `{needle}`", paint("OK:", 32), hits.len());
            }
            Ok(0)
        }
        other => Err(format!("unknown query operation `{other}` (expected symbols|references|callgraph|includers|modules|search)")),
    }
}

// ---------------------------------------------------------------------------
// `kaon refactor rename <OLD> <NEW> [SOURCE_DIR] [--apply] [--json]`
// ---------------------------------------------------------------------------

pub fn refactor_cmd(args: &[String]) -> Result<u8, String> {
    let op = args.first().map(String::as_str).unwrap_or("");
    if matches!(
        op,
        "extract-var"
            | "extract-fn"
            | "inline-var"
            | "gen-def"
            | "pragma-once"
            | "implement-overrides"
            | "deducing-this"
            | "range-for"
            | "pack-struct"
            | "prune-includes"
    ) {
        return refactor_ast_cmd(op, &args[1..]);
    }
    if op != "rename" || args.len() < 3 {
        return Err("usage: kaon refactor <rename OLD NEW [SOURCE_DIR] | extract-var FILE SL:SC-EL:EC [--name X] | extract-fn FILE SL:SC-EL:EC [--name F] | inline-var FILE LINE:COL | gen-def FILE LINE | pragma-once FILE | prune-includes FILE | implement-overrides FILE LINE | deducing-this FILE LINE | range-for FILE LINE | pack-struct FILE LINE> [--workspace DIR] [--verify] [--apply|--dry-run] [--json]".into());
    }
    let old_name = &args[1];
    let new_name = &args[2];
    let mut workspace_arg: Option<String> = None;
    // As with the other refactorings, files are only written with `--apply`.
    let mut dry_run = true;
    let mut as_json = false;
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--apply" => dry_run = false,
            "--dry-run" => dry_run = true,
            "--json" => as_json = true,
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            a if a.starts_with("--workspace=") => {
                workspace_arg = Some(a.trim_start_matches("--workspace=").to_string());
            }
            a if !a.starts_with('-') && workspace_arg.is_none() => {
                if !Path::new(a).is_dir() {
                    return Err(format!("refactor: there is no folder `{a}`"));
                }
                workspace_arg = Some(a.to_string());
            }
            other => return Err(format!("unknown refactor option `{other}`")),
        }
        i += 1;
    }

    let root = detect_workspace(workspace_arg.as_deref());
    let (ws, _) = load_workspace(&root, false);
    let refs = ws.find_references(old_name, &HashMap::new());
    let mut by_file: BTreeMap<String, Vec<(usize, usize, usize)>> = BTreeMap::new();
    for (f, l, c, ec) in refs {
        by_file.entry(f).or_default().push((l, c, ec));
    }

    let mut total_edits = 0usize;
    let mut touched_files = Vec::new();
    for (file, mut edits) in by_file {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
        // Apply right-to-left within each line so column offsets remain exact.
        edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let mut file_edits = 0usize;
        for (ln, col, end_col) in edits {
            if let Some(line) = lines.get_mut(ln) {
                if line.get(col..end_col) == Some(old_name.as_str()) {
                    line.replace_range(col..end_col, new_name);
                    file_edits += 1;
                }
            }
        }
        if file_edits > 0 {
            total_edits += file_edits;
            touched_files.push((file.clone(), file_edits));
            if !dry_run {
                fs::write(&file, lines.join("\n")).map_err(|e| format!("write {file}: {e}"))?;
            }
        }
    }

    if as_json {
        println!(
            "{:#}",
            json!({
                "old": old_name,
                "new": new_name,
                "dry_run": dry_run,
                "total_edits": total_edits,
                "files": touched_files.iter().map(|(f, n)| json!({"file": f, "edits": n})).collect::<Vec<_>>()
            })
        );
    } else {
        let (done, mode) = if dry_run { ("Would rename", "; pass --apply to write") } else { ("Renamed", "") };
        for (f, n) in &touched_files {
            println!("  {f}: {n} edit(s)");
        }
        println!(
            "{} {done} `{old_name}` -> `{new_name}` ({total_edits} edits across {} file(s)){mode}",
            paint("OK:", 32),
            touched_files.len()
        );
    }
    Ok(0)
}

fn parse_pos_pair(s: &str) -> Result<(usize, usize), String> {
    if let Some((l, c)) = s.split_once(':') {
        let ln: usize = l.parse().map_err(|_| format!("invalid line `{l}`"))?;
        let col: usize = c.parse().map_err(|_| format!("invalid col `{c}`"))?;
        Ok((ln.saturating_sub(1), col.saturating_sub(1)))
    } else {
        let ln: usize = s.parse().map_err(|_| format!("invalid line `{s}`"))?;
        Ok((ln.saturating_sub(1), 0))
    }
}

fn refactor_ast_cmd(op: &str, args: &[String]) -> Result<u8, String> {
    let needs_pos = !matches!(op, "pragma-once" | "prune-includes");
    if args.is_empty() || (needs_pos && args.len() < 2) {
        let pos_hint = if needs_pos { " <RANGE_OR_POS>" } else { "" };
        return Err(format!(
            "usage: kaon refactor {op} <FILE>{pos_hint} [--name IDENT] [--verify] [--apply] [--json]"
        ));
    }
    let file = normalize(&slashes(&absolute(&args[0])));
    let pos_arg = if needs_pos { args[1].as_str() } else { "1" };
    let mut name_override: Option<String> = None;
    let mut workspace_arg: Option<String> = None;
    let mut apply = false;
    let mut verify = false;
    let mut as_json = false;
    let mut i = if needs_pos { 2 } else { 1 };
    while i < args.len() {
        match args[i].as_str() {
            "--apply" => apply = true,
            "--dry-run" => apply = false,
            "--verify" => verify = true,
            "--json" => as_json = true,
            "--name" => {
                i += 1;
                name_override = Some(args.get(i).ok_or("--name needs an identifier")?.clone());
            }
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            other => return Err(format!("unknown refactor option `{other}`")),
        }
        i += 1;
    }

    let text = fs::read_to_string(&file).map_err(|e| format!("cannot read `{file}`: {e}"))?;
    let root = detect_workspace(workspace_arg.as_deref());
    let (ws, _) = load_workspace(&root, false);

    let action = match op {
        "extract-var" => {
            let (s, e) = pos_arg.split_once('-').ok_or("extract-var requires SL:SC-EL:EC range (1-indexed)")?;
            let (sl, sc) = parse_pos_pair(s)?;
            let (el, ec) = parse_pos_pair(e)?;
            let vname = name_override.as_deref().unwrap_or("extracted");
            crate::refactor::extract_variable(&file, &text, sl, sc, el, ec, vname)
        }
        "extract-fn" => {
            let (s, e) = pos_arg.split_once('-').ok_or("extract-fn requires SL:SC-EL:EC range (1-indexed)")?;
            let (sl, sc) = parse_pos_pair(s)?;
            let (el, ec) = parse_pos_pair(e)?;
            let fname = name_override.as_deref().unwrap_or("extracted_helper");
            let types = || crate::clang_sema::query_sema_ast(&ws, &file, &text);
            crate::refactor::extract_function(&file, &text, sl, sc, el, ec, fname, &types)
        }
        "inline-var" => {
            let (ln, col) = parse_pos_pair(pos_arg)?;
            crate::refactor::inline_variable(&file, &text, ln, col)
        }
        "gen-def" => {
            let (ln, _) = parse_pos_pair(pos_arg)?;
            crate::refactor::generate_definition(&ws, &file, &text, ln)
        }
        "pragma-once" => crate::refactor::modernize_header_guard(&file, &text),
        "implement-overrides" => {
            let (ln, _) = parse_pos_pair(pos_arg)?;
            crate::refactor::implement_pure_virtuals(&ws, &file, &text, ln)
        }
        "deducing-this" => {
            let (ln, _) = parse_pos_pair(pos_arg)?;
            crate::refactor::modernize_deducing_this(&file, &text, ln)
        }
        "range-for" => {
            let (ln, _) = parse_pos_pair(pos_arg)?;
            crate::refactor::modernize_range_for(&file, &text, ln)
        }
        "pack-struct" => {
            let (ln, _) = parse_pos_pair(pos_arg)?;
            crate::refactor::pack_struct_fields(&ws, &file, &text, ln)
        }
        "prune-includes" => crate::refactor::prune_unused_includes(&ws, &file, &text),
        _ => None,
    }
    .ok_or_else(|| format!("refactoring `{op}` is not applicable at `{pos_arg}`"))?;

    let mut by_file: BTreeMap<String, Vec<crate::refactor::TextEdit>> = BTreeMap::new();
    for e in &action.edits {
        by_file.entry(e.file.clone()).or_default().push(e.clone());
    }

    // Speculative cross-TU Clang zero-regression verification before writing.
    let mut verify_passed = true;
    let mut verify_reports = Vec::new();
    if verify {
        for (f, edits) in &by_file {
            let cur = fs::read_to_string(f).unwrap_or_default();
            let updated = crate::refactor::apply_text_edits(&cur, edits);
            let vr = crate::refactor::verify_refactor_cross_tu(&ws, f, &cur, &updated);
            if !vr.passed {
                verify_passed = false;
            }
            verify_reports.push((f.clone(), vr));
        }
        if !verify_passed && !as_json {
            for (f, vr) in &verify_reports {
                if !vr.passed {
                    eprintln!(
                        "{} Clang verification failed for `{f}` ({} -> {} errors): {:?}",
                        paint("ERR:", 31),
                        vr.before_errors,
                        vr.after_errors,
                        vr.new_messages
                    );
                }
            }
            return Err("aborted: speculative Clang verification detected new compiler errors".into());
        }
    }

    let did_apply = apply && verify_passed;
    if did_apply {
        for (f, edits) in &by_file {
            let cur = fs::read_to_string(f).unwrap_or_default();
            let updated = crate::refactor::apply_text_edits(&cur, edits);
            fs::write(f, updated).map_err(|e| format!("cannot write `{f}`: {e}"))?;
        }
    }

    if as_json {
        let j = json!({
            "title": action.title,
            "kind": action.kind,
            "applied": did_apply,
            "verified": if verify { json!(verify_passed) } else { json!(null) },
            "verify_reports": verify_reports.iter().map(|(f, vr)| json!({
                "file": f,
                "passed": vr.passed,
                "before_errors": vr.before_errors,
                "after_errors": vr.after_errors,
                "new_messages": vr.new_messages
            })).collect::<Vec<_>>(),
            "edits": action.edits.iter().map(|e| json!({
                "file": e.file,
                "start_line": e.start_line + 1,
                "start_col": e.start_col + 1,
                "end_line": e.end_line + 1,
                "end_col": e.end_col + 1,
                "new_text": e.new_text
            })).collect::<Vec<_>>()
        });
        println!("{j:#}");
        if verify && !verify_passed {
            return Ok(1);
        }
    } else {
        let mode = if did_apply { "applied" } else { "dry-run; pass --apply to write" };
        let vtag = if verify { " [Clang-verified: 0 new errors]" } else { "" };
        println!("{} {} ({mode}){vtag}", paint("OK:", 32), action.title);
        for (f, edits) in &by_file {
            println!("  {f}: {} edit(s)", edits.len());
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// `kaon lint [--workspace DIR] [-j N] [--checks LIST] [--fix]`
// ---------------------------------------------------------------------------

pub fn lint_cmd(args: &[String]) -> Result<u8, String> {
    let mut workspace_arg: Option<String> = None;
    let mut jobs = std::thread::available_parallelism().map_or(4, |p| p.get());
    let mut checks: Option<String> = None;
    let mut fix = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--fix" => fix = true,
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            "-j" => {
                i += 1;
                jobs = args.get(i).ok_or("-j needs a number")?.parse().map_err(|_| "invalid -j")?;
            }
            "--checks" => {
                i += 1;
                checks = Some(args.get(i).ok_or("--checks needs a value")?.clone());
            }
            other => return Err(format!("unknown lint option `{other}`")),
        }
        i += 1;
    }

    let tidy = crate::clang_sema::ClangToolchain::discover()
        .clang_tidy
        .clone()
        .ok_or("`clang-tidy` not found on PATH or in llvm-mingw (required for `kaon lint`)")?;
    let root = detect_workspace(workspace_arg.as_deref());
    let mut ws = CppWorkspaceIndex::new(&root);
    ws.load_compile_commands();
    let files: Vec<(String, String)> = ws
        .compile_db
        .values()
        .map(|c| (c.file.clone(), c.directory.clone()))
        .collect();
    if files.is_empty() {
        // Fallback when no compile_commands.json exists: lint workspace C++ files via KCAS-cached clang_sema::run_clang_tidy.
        ws.index_workspace();
        let mut total_diags = 0usize;
        let mut total_fixes = 0usize;
        for f in ws.files.keys() {
            if let Some(report) = crate::clang_sema::run_clang_tidy(&ws, f, checks.as_deref()) {
                for d in &report.diagnostics {
                    println!("{f}:{}:{}: [{}] {}", d.line + 1, d.col + 1, d.check_name, d.message);
                    total_diags += 1;
                }
                if fix && !report.fixes.is_empty() {
                    let cur_key = path_key(f);
                    let file_fixes: Vec<_> = report
                        .fixes
                        .iter()
                        .filter(|fx| fx.file.is_empty() || path_key(&fx.file) == cur_key)
                        .cloned()
                        .collect();
                    if !file_fixes.is_empty() {
                        if let Ok(src) = fs::read_to_string(f) {
                            let updated = crate::clang_sema::apply_tidy_fixes(&src, &file_fixes);
                            if updated != src {
                                let _ = fs::write(f, updated);
                                total_fixes += file_fixes.len();
                            }
                        }
                    }
                }
            }
        }
        println!(
            "{} Linted {} file(s) via clang-tidy ({total_diags} diagnostic(s), {total_fixes} fix(es) applied)",
            paint("OK:", 32),
            ws.files.len()
        );
        return Ok(0);
    }

    let workers = jobs.max(1).min(files.len());
    let chunk_size = (files.len() + workers - 1) / workers;
    let mut failures = 0usize;
    let outputs: Vec<Vec<(String, bool, String)>> = std::thread::scope(|s| {
        let handles: Vec<_> = files
            .chunks(chunk_size.max(1))
            .map(|ch| {
                let tidy = tidy.clone();
                let checks = checks.clone();
                s.spawn(move || {
                    let mut local = Vec::new();
                    for (f, dir) in ch {
                        let mut cmd = Command::new(&tidy);
                        cmd.arg("-p").arg(dir);
                        if let Some(c) = &checks {
                            cmd.arg(format!("-checks={c}"));
                        }
                        if fix {
                            cmd.arg("--fix");
                        }
                        cmd.arg(f);
                        match cmd.output() {
                            Ok(o) => {
                                let out = format!(
                                    "{}{}",
                                    String::from_utf8_lossy(&o.stdout),
                                    String::from_utf8_lossy(&o.stderr)
                                );
                                local.push((f.clone(), o.status.success(), out));
                            }
                            Err(e) => local.push((f.clone(), false, format!("spawn clang-tidy: {e}"))),
                        }
                    }
                    local
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });

    for batch in outputs {
        for (f, ok, out) in batch {
            if !out.trim().is_empty() {
                print!("{out}");
            }
            if !ok {
                failures += 1;
                eprintln!("{} clang-tidy reported issues in `{f}`", paint("WARN:", 33));
            }
        }
    }
    println!(
        "{} Linted {} translation unit(s) ({failures} with diagnostics)",
        paint("OK:", 32),
        files.len()
    );
    Ok(if failures == 0 { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// `kaon modularize <FILE> [--module NAME] [--out DIR] [--dry-run]`
// ---------------------------------------------------------------------------

pub fn modularize_cmd(args: &[String]) -> Result<u8, String> {
    let mut input: Option<String> = None;
    let mut mod_name: Option<String> = None;
    let mut out_dir: Option<String> = None;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--module" => {
                i += 1;
                mod_name = Some(args.get(i).ok_or("--module needs a name")?.clone());
            }
            "--out" => {
                i += 1;
                out_dir = Some(args.get(i).ok_or("--out needs a directory")?.clone());
            }
            a if !a.starts_with('-') && input.is_none() => input = Some(a.to_string()),
            other => return Err(format!("unknown modularize option `{other}`")),
        }
        i += 1;
    }

    let hdr = input.ok_or("usage: kaon modularize <HEADER> [--module NAME] [--out DIR] [--dry-run]")?;
    let abs_hdr = normalize(&slashes(&absolute(&hdr)));
    let text = fs::read_to_string(&abs_hdr).map_err(|e| format!("read {abs_hdr}: {e}"))?;
    let stem = Path::new(&abs_hdr)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wrapped");
    let mname = mod_name.unwrap_or_else(|| stem.replace('-', "_"));
    let fi = crate::cpp_index::index_cpp_text(&abs_hdr, &text, &[], "");

    let mut exported_names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for s in &fi.symbols {
        if !s.qualified.is_empty() && !s.qualified.contains("::") && seen.insert(s.qualified.clone()) {
            exported_names.push(s.qualified.clone());
        }
    }
    let header_filename = Path::new(&abs_hdr)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&hdr);

    let mut cppm = String::new();
    cppm.push_str("// Generated by `kaon modularize` (C++20/23 module wrapper)\n");
    cppm.push_str("module;\n");
    cppm.push_str(&format!("#include \"{header_filename}\"\n\n"));
    cppm.push_str(&format!("export module {mname};\n\n"));
    if !exported_names.is_empty() {
        cppm.push_str("export {\n");
        for n in &exported_names {
            cppm.push_str(&format!("    using ::{n};\n"));
        }
        cppm.push_str("}\n");
    }

    let dst_dir = out_dir.unwrap_or_else(|| crate::util::dirname(&abs_hdr).to_string());
    let dst = join(&dst_dir, &format!("{mname}.cppm"));
    if dry_run {
        print!("{cppm}");
    } else {
        let _ = mkdir(&dst_dir);
        fs::write(&dst, &cppm).map_err(|e| format!("write {dst}: {e}"))?;
        println!(
            "{} Generated C++20/23 module `{mname}` -> `{dst}` ({} exported symbol(s))",
            paint("OK:", 32),
            exported_names.len()
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// `kaon inspect <op> <FILE> [LINE:COL] [--workspace DIR]`
// ---------------------------------------------------------------------------

pub fn inspect_cmd(args: &[String]) -> Result<u8, String> {
    if args.is_empty() {
        return Err(
            "usage: kaon inspect <hover|symbols|references|tokens|inlay|links|modules|module-plan|sema|macros|tidy|analyze|layout|includes|remarks|time|effects|hotpath|api-diff|architecture|critical-path|toolchain> [FILE|DIR] [FILE2|LINE:COL] [--workspace DIR]"
                .into(),
        );
    }
    if args[0] == "architecture" {
        let mut ws_arg: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--workspace" | "-C" => {
                    i += 1;
                    ws_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
                }
                a if !a.starts_with('-') && ws_arg.is_none() => ws_arg = Some(a.to_string()),
                other => return Err(format!("unknown inspect architecture option `{other}`")),
            }
            i += 1;
        }
        let root = detect_workspace(ws_arg.as_deref());
        let (ws, _) = load_workspace(&root, false);
        let rep = ws.analyze_include_architecture();
        let j = json!({
            "total_files": rep.total_files,
            "total_edges": rep.total_edges,
            "cycle_count": rep.cycles.len(),
            "cycles": rep.cycles,
            "top_bottlenecks": rep.top_bottlenecks.iter().map(|h| json!({
                "file": h.file,
                "direct_includes": h.direct_includes,
                "direct_includers": h.direct_includers,
                "transitive_deps": h.transitive_deps,
                "transitive_includers": h.transitive_includers,
                "blast_score": h.blast_score
            })).collect::<Vec<_>>()
        });
        println!("{j:#}");
        return Ok(0);
    }
    if args[0] == "critical-path" {
        let build_dir = args.get(1).ok_or("usage: kaon inspect critical-path <BUILD_DIR>")?;
        let graph = crate::exec::load_graph(build_dir)?;
        let timings = crate::exec::TimingStore::load(build_dir);
        let rep = graph.compute_critical_path(&timings);
        let zero_slack_nodes = rep.nodes.iter().filter(|n| n.on_critical_path).count();
        let max_slack_ms = rep.nodes.iter().map(|n| n.slack_ms).max().unwrap_or(0);
        let j = json!({
            "total_edges": rep.total_edges,
            "makespan_ms": rep.makespan_ms,
            "total_cpu_ms": rep.total_cpu_ms,
            "max_parallelism": (rep.max_parallelism * 100.0).round() / 100.0,
            "zero_slack_nodes": zero_slack_nodes,
            "max_slack_ms": max_slack_ms,
            "critical_chain": rep.critical_chain.iter().map(|n| json!({
                "output": n.output,
                "duration_ms": n.duration_ms,
                "earliest_start_ms": n.earliest_start_ms,
                "earliest_finish_ms": n.earliest_finish_ms,
                "slack_ms": n.slack_ms
            })).collect::<Vec<_>>()
        });
        println!("{j:#}");
        return Ok(0);
    }
    if args.len() < 2 {
        return Err(
            "usage: kaon inspect <hover|symbols|references|tokens|inlay|links|modules|module-plan|sema|macros|tidy|analyze|layout|includes|remarks|time|effects|hotpath|api-diff|architecture|critical-path|toolchain> <FILE> [FILE2|LINE:COL] [--workspace DIR]"
                .into(),
        );
    }
    if args[0] == "api-diff" {
        if args.len() < 3 {
            return Err("usage: kaon inspect api-diff <OLD_FILE> <NEW_FILE>".into());
        }
        let old_src = fs::read_to_string(&args[1]).map_err(|e| format!("read {}: {e}", args[1]))?;
        let new_src = fs::read_to_string(&args[2]).map_err(|e| format!("read {}: {e}", args[2]))?;
        let d = crate::cpp_index::diff_cpp_api_surface(&old_src, &new_src);
        let j = json!({
            "breaking": d.breaking,
            "added": d.added,
            "removed": d.removed,
            "changed": d.changed.iter().map(|c| json!({"symbol": c.symbol, "old": c.old_sig, "new": c.new_sig})).collect::<Vec<_>>()
        });
        println!("{j:#}");
        return Ok(0);
    }
    let op = args[0].as_str();
    let file = normalize(&slashes(&absolute(&args[1])));
    let mut line_col: Option<(usize, usize)> = None;
    let mut workspace_arg: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            a if a.contains(':') && line_col.is_none() => {
                let (l, c) = a.split_once(':').unwrap();
                let ln: usize = l.parse().map_err(|_| "invalid line number")?;
                let col: usize = c.parse().map_err(|_| "invalid column number")?;
                line_col = Some((ln.saturating_sub(1), col.saturating_sub(1)));
            }
            other => return Err(format!("unknown inspect option `{other}`")),
        }
        i += 1;
    }

    let root = detect_workspace(workspace_arg.as_deref());
    let (mut ws, _) = load_workspace(&root, false);
    let text = fs::read_to_string(&file).map_err(|e| format!("read {file}: {e}"))?;
    ws.update_file(&file, &text);

    let result = match op {
        "symbols" => {
            let syms: Vec<Json> = ws
                .files
                .get(&file)
                .map(|fi| {
                    fi.symbols
                        .iter()
                        .map(|s| json!({"name": s.name, "qualified": s.qualified, "kind": sym_kind_name(s.kind), "line": s.line + 1, "col": s.col + 1, "signature": s.signature, "params": s.params}))
                        .collect()
                })
                .unwrap_or_default();
            Json::Array(syms)
        }
        "hover" => {
            let (ln, col) = line_col.ok_or("inspect hover requires LINE:COL")?;
            let line = text.lines().nth(ln).unwrap_or("");
            let word = extract_word(line, col);
            let defs = ws.find_definitions(&word, &file);
            if let Some(s) = defs.first() {
                json!({"word": word, "qualified": s.qualified, "signature": s.signature, "doc": s.doc, "file": s.file, "line": s.line + 1})
            } else {
                Json::Null
            }
        }
        "references" => {
            let (ln, col) = line_col.ok_or("inspect references requires LINE:COL")?;
            let line = text.lines().nth(ln).unwrap_or("");
            let word = extract_word(line, col);
            let refs = ws.find_references(&word, &HashMap::new());
            Json::Array(
                refs.into_iter()
                    .map(|(f, l, c, ec)| json!({"file": f, "line": l + 1, "col": c + 1, "end_col": ec + 1}))
                    .collect(),
            )
        }
        "tokens" => {
            let total_lines = text.lines().count();
            let toks = ws.compute_semantic_tokens(&text, 0, total_lines);
            json!({"count": toks.len() / 5, "data": toks})
        }
        "inlay" => {
            let total_lines = text.lines().count();
            let hints = ws.compute_inlay_hints(&file, &text, 0, total_lines);
            Json::Array(
                hints
                    .into_iter()
                    .map(|h| json!({"line": h.line + 1, "col": h.col + 1, "label": h.label, "kind": h.kind}))
                    .collect(),
            )
        }
        "links" => {
            let mut links = Vec::new();
            if let Some(fi) = ws.files.get(&file) {
                for inc in &fi.includes {
                    links.push(json!({"type": "include", "line": inc.line + 1, "target": inc.header, "resolved": inc.resolved}));
                }
                for imp in &fi.module_imports {
                    links.push(json!({"type": "import", "line": imp.line + 1, "target": imp.module_name, "resolved": imp.resolved}));
                }
            }
            Json::Array(links)
        }
        "modules" => {
            let info = cpp_modules::scan_cpp_module(&text);
            json!({"file": file, "provides": info.provides, "requires": info.requires, "is_module_unit": info.is_module_unit})
        }
        "sema" => match crate::clang_sema::query_sema_ast(&ws, &file, &text) {
            Some(info) => json!({
                "from_cache": info.from_cache,
                "symbols": info.symbols.iter().map(|s| json!({
                    "name": s.name, "kind": s.kind, "line": s.line + 1, "col": s.col + 1,
                    "qual_type": s.qual_type, "desugared": s.desugared_type, "is_auto": s.is_auto
                })).collect::<Vec<_>>()
            }),
            None => json!({"error": "clang++ unavailable or AST dump failed"}),
        },
        "macros" => match crate::clang_sema::query_macros_and_branches(&ws, &file, &text) {
            Some(m) => json!({
                "from_cache": m.from_cache,
                "define_count": m.defines.len(),
                "inactive_branches": m.inactive_ranges.iter().map(|r| json!({
                    "start_line": r.start_line + 1, "end_line": r.end_line + 1, "reason": r.reason
                })).collect::<Vec<_>>()
            }),
            None => json!({"error": "clang++ unavailable"}),
        },
        "layout" => {
            let layouts = crate::clang_sema::query_record_layouts(&ws, &file, &text);
            Json::Array(
                layouts
                    .into_iter()
                    .map(|l| {
                        json!({
                            "name": l.name,
                            "kind": l.kind,
                            "sizeof": l.sizeof_bytes,
                            "alignof": l.alignof_bytes,
                            "padding_bytes": l.padding_bytes,
                            "cache_lines": l.cache_lines,
                            "optimal_sizeof": l.optimal_sizeof,
                            "savings_bytes": l.savings_bytes,
                            "optimal_order": l.optimal_order,
                            "from_cache": l.from_cache,
                            "fields": l.fields.iter().map(|f| json!({"offset": f.offset, "type": f.ty, "name": f.name, "size": f.size, "align": f.align})).collect::<Vec<_>>()
                        })
                    })
                    .collect(),
            )
        }
        "includes" => {
            let bloat = crate::clang_sema::query_include_bloat(&ws, &file);
            Json::Array(
                bloat
                    .into_iter()
                    .map(|e| json!({"header": e.header, "transitive_count": e.transitive_count, "max_depth": e.max_depth}))
                    .collect(),
            )
        }
        "remarks" => {
            let remarks = crate::clang_sema::query_opt_remarks(&ws, &file, &text);
            Json::Array(
                remarks
                    .into_iter()
                    .map(|r| json!({"line": r.line + 1, "col": r.col + 1, "pass": r.pass, "kind": r.kind, "message": r.message}))
                    .collect(),
            )
        }
        "time" => match crate::clang_sema::query_time_trace(&ws, &file) {
            Some(rep) => json!({
                "total_ms": (rep.total_us as f64) / 1000.0,
                "frontend_ms": (rep.frontend_us as f64) / 1000.0,
                "from_cache": rep.from_cache,
                "top_headers": rep.top_headers.iter().map(|h| json!({"category": h.category, "header": h.name, "ms": (h.total_us as f64) / 1000.0, "count": h.count})).collect::<Vec<_>>(),
                "top_templates": rep.top_templates.iter().map(|t| json!({"category": t.category, "template": t.name, "ms": (t.total_us as f64) / 1000.0, "count": t.count})).collect::<Vec<_>>()
            }),
            None => json!({"error": "clang++ -ftime-trace unavailable"}),
        },
        "effects" => {
            let effects = ws.analyze_effects(&file);
            Json::Array(
                effects
                    .into_iter()
                    .map(|e| json!({"name": e.name, "qualified": e.qualified, "line": e.line + 1, "allocates": e.allocates, "throws": e.throws, "locks": e.locks, "via": e.via}))
                    .collect(),
            )
        }
        "hotpath" => {
            let findings = crate::refactor::audit_hotpath(&ws, &file, &text);
            Json::Array(
                findings
                    .into_iter()
                    .map(|f| json!({"category": f.category, "line": f.line + 1, "symbol": f.symbol, "message": f.message}))
                    .collect(),
            )
        }
        "analyze" => match crate::clang_sema::query_static_analysis(&ws, &file, &text) {
            Some(rep) => json!({
                "from_cache": rep.from_cache,
                "findings": rep.findings.iter().map(|f| json!({
                    "line": f.line + 1, "col": f.col + 1, "checker": f.checker, "message": f.message, "notes": f.notes
                })).collect::<Vec<_>>()
            }),
            None => json!({"error": "clang++ --analyze unavailable"}),
        },
        "module-plan" => {
            let srcs: Vec<(String, String)> = ws
                .files
                .keys()
                .filter(|f| cpp_modules::is_module_interface_ext(f) || ws.files.get(*f).is_some_and(|fi| fi.module_name.is_some()))
                .map(|f| (f.clone(), f.clone()))
                .collect();
            match cpp_modules::analyze_target_modules(&srcs) {
                Ok(mg) => {
                    let waves = mg.plan_waves(&join(&root, ".kaon/pcm"));
                    json!({
                        "wave_count": waves.len(),
                        "waves": waves.iter().enumerate().map(|(wi, w)| json!({
                            "wave": wi,
                            "modules": w.iter().map(|m| json!({
                                "module": m.module, "source": m.source, "pcm": m.pcm, "requires": m.requires, "command": m.command
                            })).collect::<Vec<_>>()
                        })).collect::<Vec<_>>()
                    })
                }
                Err(e) => json!({"error": e}),
            }
        }
        "tidy" => match crate::clang_sema::run_clang_tidy(&ws, &file, None) {
            Some(r) => json!({
                "from_cache": r.from_cache,
                "diagnostics": r.diagnostics.iter().map(|d| json!({
                    "line": d.line + 1, "col": d.col + 1, "check": d.check_name, "message": d.message
                })).collect::<Vec<_>>(),
                "fixes": r.fixes.iter().map(|f| json!({
                    "offset": f.offset, "length": f.length, "replacement": f.replacement, "check": f.check_name
                })).collect::<Vec<_>>()
            }),
            None => json!({"error": "clang-tidy unavailable"}),
        },
        "p1689" => match crate::clang_sema::run_clang_scan_deps(&ws, &file) {
            Some(r) => json!({"file": r.file, "from_cache": r.from_cache, "provides": r.provides, "requires": r.requires}),
            None => json!({"error": "clang-scan-deps unavailable"}),
        },
        "toolchain" => json!(crate::clang_sema::toolchain_summary()),
        other => return Err(format!("unknown inspect operation `{other}`")),
    };
    println!("{result:#}");
    Ok(0)
}

fn extract_word(line: &str, col: usize) -> String {
    let b = line.as_bytes();
    if b.is_empty() {
        return String::new();
    }
    let c = col.min(b.len().saturating_sub(1));
    if !line.is_char_boundary(c) {
        return String::new();
    }
    let mut s = c;
    while s > 0 && (b[s - 1].is_ascii_alphanumeric() || b[s - 1] == b'_') {
        s -= 1;
    }
    let mut e = c;
    while e < b.len() && (b[e].is_ascii_alphanumeric() || b[e] == b'_') {
        e += 1;
    }
    if !line.is_char_boundary(s) || !line.is_char_boundary(e) {
        return String::new();
    }
    line[s..e].to_string()
}

// ---------------------------------------------------------------------------
// `kaon command <FILE> [--workspace DIR] [--json]`
// ---------------------------------------------------------------------------

pub fn command_cmd(args: &[String]) -> Result<u8, String> {
    let mut file_arg: Option<String> = None;
    let mut workspace_arg: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--workspace" | "-C" => {
                i += 1;
                workspace_arg = Some(args.get(i).ok_or("--workspace needs a path")?.clone());
            }
            a if !a.starts_with('-') && file_arg.is_none() => file_arg = Some(a.to_string()),
            other => return Err(format!("unknown command option `{other}`")),
        }
        i += 1;
    }
    let file = normalize(&slashes(&absolute(&file_arg.ok_or("usage: kaon command <FILE> [--workspace DIR] [--json]")?)));
    let root = detect_workspace(workspace_arg.as_deref());
    let (ws, _) = load_workspace(&root, false);
    let contexts = ws.header_contexts_for(&file);
    let cmd = ws.compile_cmd_for(&file);

    if as_json {
        let j = match cmd {
            Some(c) => json!({
                "file": file,
                "active_config": ws.active_config,
                "context_tu": c.file,
                "header_contexts": contexts,
                "directory": c.directory,
                "compiler": c.compiler,
                "std": c.std_flag.clone().unwrap_or_else(|| "-std=c++23".into()),
                "args": c.args
            }),
            None => json!({
                "file": file,
                "active_config": ws.active_config,
                "header_contexts": contexts,
                "compiler": crate::xclang::tool("clang++").or_else(|| which("clang++")).or_else(|| which("g++")).unwrap_or_else(|| "clang++".into()),
                "std": "-std=c++23",
                "args": ["-std=c++23"]
            }),
        };
        println!("{j:#}");
    } else if let Some(c) = cmd {
        println!("File:       {file}");
        println!("Context TU: {}", c.file);
        if !contexts.is_empty() {
            println!("Includers:  {}", contexts.join(", "));
        }
        println!("Directory:  {}", c.directory);
        println!("Command:    {} {}", c.compiler, c.args.join(" "));
    } else {
        println!("File:    {file}");
        println!("Command: clang++ -std=c++23 -fsyntax-only {file} (no compile_commands.json entry)");
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// `kaon scan [DIR] [--json]`
// ---------------------------------------------------------------------------

pub fn scan_cmd(args: &[String]) -> Result<u8, String> {
    let mut dir_arg: Option<String> = None;
    let mut as_json = false;
    for a in args {
        if a == "--json" {
            as_json = true;
        } else if !a.starts_with('-') && dir_arg.is_none() {
            dir_arg = Some(a.clone());
        } else {
            return Err(format!("unknown scan option `{a}`"));
        }
    }
    let root = detect_workspace(dir_arg.as_deref());
    let t0 = Instant::now();
    let (ws, _) = load_workspace(&root, false);
    let mut mod_sources: Vec<(String, String)> = Vec::new();
    let mut total_includes = 0usize;
    for (file, fi) in &ws.files {
        total_includes += fi.includes.len();
        if fi.module_name.is_some() || !fi.module_imports.is_empty() {
            mod_sources.push((file.clone(), file.clone()));
        }
    }
    let graph_res = cpp_modules::analyze_target_modules(&mod_sources);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        let (order, cycle_err) = match graph_res {
            Ok(g) => (g.topo_interfaces, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        println!(
            "{:#}",
            json!({
                "workspace": root,
                "files_scanned": ws.files.len(),
                "includes": total_includes,
                "module_units": mod_sources.len(),
                "topo_order": order,
                "cycle_error": cycle_err,
                "elapsed_ms": (elapsed_ms * 10.0).round() / 10.0
            })
        );
    } else {
        println!(
            "{} Scanned {} file(s) in {elapsed_ms:.1} ms: {} #include(s), {} C++20/23 module unit(s)",
            paint("OK:", 32),
            ws.files.len(),
            total_includes,
            mod_sources.len()
        );
        match graph_res {
            Ok(g) if !g.topo_interfaces.is_empty() => {
                println!("  Module compile order:");
                for m in &g.topo_interfaces {
                    println!("    {m}");
                }
            }
            Err(e) => eprintln!("{} {e}", paint("ERROR:", 31)),
            _ => {}
        }
    }
    Ok(0)
}

/// Live hardware microbenchmark suite measuring active SIMD ISA, KCAS v3 Fast/Deep codecs,
/// 4x-unrolled FastCDC chunking, 24-bit TrigramIndex, Tarjan SCC, and CPM critical-path solver.
pub fn bench_cmd(args: &[String]) -> Result<u8, String> {
    let as_json = args.iter().any(|a| a == "--json");
    let isa = crate::simd::active_isa_tier();

    // 1. Prepare a realistic 2 MiB mixed structured + C++ text payload
    let mut payload = Vec::with_capacity(2 * 1024 * 1024);
    let mut i = 0u64;
    while payload.len() < 2 * 1024 * 1024 {
        let s = format!(
            "namespace core_{:02} {{ inline double step_{:04}(double dt) noexcept {{ return dt * 0.0166667 + {}; }} }}\n",
            i % 32,
            i % 1024,
            i.wrapping_mul(2654435761) & 0xFFFF
        );
        payload.extend_from_slice(s.as_bytes());
        i += 1;
    }
    payload.truncate(2 * 1024 * 1024);
    let mb = (payload.len() as f64) / (1024.0 * 1024.0);

    // 2. SIMD find_byte & match_len_simd throughput (16 passes = 32 MiB)
    let t0 = Instant::now();
    let mut acc = 0usize;
    for _ in 0..16 {
        acc = acc.wrapping_add(crate::simd::find_byte(&payload, 0xFF));
    }
    let find_gibs = (16.0 * mb / 1024.0) / t0.elapsed().as_secs_f64().max(1e-9);

    let mut payload_b = payload.clone();
    if let Some(last) = payload_b.last_mut() {
        *last ^= 1;
    }
    let t0 = Instant::now();
    for _ in 0..16 {
        acc = acc.wrapping_add(crate::simd::match_len_simd(&payload, &payload_b));
    }
    let match_gibs = (16.0 * mb / 1024.0) / t0.elapsed().as_secs_f64().max(1e-9);

    // 3. FastCDC 4x-unrolled Gear chunking throughput (8 passes = 16 MiB)
    let t0 = Instant::now();
    let mut cdc_chunks = 0usize;
    for _ in 0..8 {
        cdc_chunks = crate::cas::fastcdc_chunk(&payload).len();
    }
    let cdc_mibs = (8.0 * mb) / t0.elapsed().as_secs_f64().max(1e-9);

    // 4. KCAS v3 Fast (LZ77) encode & decode (8 passes = 16 MiB steady-state)
    let enc_fast = crate::cas::encode_kcas_profile(&payload, crate::cas::CompressionProfile::Fast);
    let t0 = Instant::now();
    for _ in 0..8 {
        let e = crate::cas::encode_kcas_profile(&payload, crate::cas::CompressionProfile::Fast);
        acc = acc.wrapping_add(e.len());
    }
    let fast_enc_mibs = (8.0 * mb) / t0.elapsed().as_secs_f64().max(1e-9);
    let t0 = Instant::now();
    for _ in 0..8 {
        let dec_fast = crate::cas::decode_kcas(&enc_fast)?;
        if dec_fast.len() != payload.len() {
            return Err("KCAS Fast benchmark verification failed".into());
        }
        acc = acc.wrapping_add(dec_fast.len());
    }
    let fast_dec_mibs = (8.0 * mb) / t0.elapsed().as_secs_f64().max(1e-9);
    let fast_ratio = (payload.len() as f64) / (enc_fast.len().max(1) as f64);

    // 5. KCAS v3 Deep (LZ77 + 8-way rANS) encode & decode (4 passes = 8 MiB steady-state)
    let enc_deep = crate::cas::encode_kcas_profile(&payload, crate::cas::CompressionProfile::Deep);
    let t0 = Instant::now();
    for _ in 0..4 {
        let e = crate::cas::encode_kcas_profile(&payload, crate::cas::CompressionProfile::Deep);
        acc = acc.wrapping_add(e.len());
    }
    let deep_enc_mibs = (4.0 * mb) / t0.elapsed().as_secs_f64().max(1e-9);
    let t0 = Instant::now();
    for _ in 0..4 {
        let dec_deep = crate::cas::decode_kcas(&enc_deep)?;
        if dec_deep.len() != payload.len() {
            return Err("KCAS Deep benchmark verification failed".into());
        }
        acc = acc.wrapping_add(dec_deep.len());
    }
    let deep_dec_mibs = (4.0 * mb) / t0.elapsed().as_secs_f64().max(1e-9);
    let deep_ratio = (payload.len() as f64) / (enc_deep.len().max(1) as f64);

    // 6. Parallel TrigramIndex build + galloping query + Tarjan SCC (200 synthetic files)
    let docs: Vec<(String, String)> = (0..200)
        .map(|k| {
            (
                format!("src/unit_{k:03}.cpp"),
                format!("namespace mod_{k} {{ void compute_kernel_{k}(int x) {{ /* target_symbol_{} */ }} }}\n", k % 10),
            )
        })
        .collect();
    let t0 = Instant::now();
    let tri = crate::cpp_index::TrigramIndex::build_parallel(&docs);
    let tri_build_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    let t0 = Instant::now();
    let mut hits = 0usize;
    for _ in 0..100 {
        hits = tri.candidate_files("target_symbol_7").len();
    }
    let tri_query_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / 100.0;

    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for k in 0..200usize {
        edges.insert(format!("h{k}.hpp"), vec![format!("h{}.hpp", (k + 1) % 200), format!("h{}.hpp", (k + 7) % 200)]);
    }
    let t0 = Instant::now();
    let arch = crate::cpp_index::analyze_include_architecture_edges(&edges);
    let tarjan_us = t0.elapsed().as_secs_f64() * 1_000_000.0;

    // 7. KDEP v4 interned dependency DB benchmark (200 TUs x 100 shared headers = 20,000 dep edges)
    let shared_hdrs: Vec<String> = (0..100).map(|h| format!("include/engine/core/module_{h:03}.hpp")).collect();
    let mut deps_db = std::collections::HashMap::with_capacity(200);
    let mut raw_dep_bytes = 0usize;
    for t in 0..200usize {
        let out = format!("obj/unit_{t:03}.o");
        raw_dep_bytes += out.len() + 16 + shared_hdrs.iter().map(|s| s.len() + 4).sum::<usize>();
        deps_db.insert(
            out,
            crate::exec::DepsEntry {
                mtime_ns: 1_700_000_000_000 + t as u64,
                deps: shared_hdrs.clone(),
                env: Vec::new(),
                shadows: Vec::new(),
            },
        );
    }
    let kdep_bytes = crate::exec::encode_deps_db_v4(&deps_db);
    let kdep_ratio = (raw_dep_bytes as f64) / (kdep_bytes.len().max(1) as f64);
    let t0 = Instant::now();
    for _ in 0..8 {
        let dec = crate::exec::decode_deps_db_bytes(&kdep_bytes);
        acc = acc.wrapping_add(dec.len());
    }
    let kdep_dec_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / 8.0;

    let t0 = Instant::now();
    for _ in 0..32 {
        let view = crate::exec::decode_deps_db_view(&kdep_bytes).expect("kdep view");
        acc = acc.wrapping_add(view.records.len());
    }
    let kdep_view_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / 32.0;

    // 8. KGRF v3 parallel zero-copy graph snapshot decode (500 edges).
    let mut bench_edges = Vec::with_capacity(500);
    let mut bench_out_to_edge = std::collections::HashMap::with_capacity(500);
    for i in 0..500usize {
        let out = format!("obj/mod_{}/unit_{i:03}.o", i / 25);
        bench_out_to_edge.insert(out.clone(), i);
        bench_edges.push(crate::exec::Edge {
            id: i,
            rule: "cxx".into(),
            outputs: vec![out],
            implicit_outputs: Vec::new(),
            inputs: vec![format!("src/mod_{}/unit_{i:03}.cpp", i / 25)],
            implicit_inputs: vec!["include/core/common.hpp".into()],
            order_only: Vec::new(),
            command: format!("clang++ -O3 -std=c++23 -c src/mod_{}/unit_{i:03}.cpp -o obj/mod_{}/unit_{i:03}.o", i / 25, i / 25),
            description: format!("CXX unit_{i:03}.o"),
            depfile: format!("obj/unit_{i:03}.o.d"),
            deps_kind: "gcc".into(),
            rspfile: String::new(),
            rspfile_content: String::new(),
            restat: false,
            generator: false,
            pool: String::new(),
            dyndep: String::new(),
            env_deps: vec!["CXXFLAGS".into()],
            cmd_hash: 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(i as u64 + 1),
        });
    }
    let bench_graph = crate::exec::BuildGraph {
        source_hash: 0xdead_beef,
        source_len: 123_456,
        source_mtime_ns: 1_700_000_000_000,
        includes: Vec::new(),
        pools: std::collections::HashMap::new(),
        edges: bench_edges,
        defaults: vec!["obj/mod_19/unit_499.o".into()],
        out_to_edge: bench_out_to_edge,
    };
    let kgrf_bytes = crate::exec::encode_graph_snapshot_bytes(&bench_graph);
    let t0 = Instant::now();
    for _ in 0..16 {
        let g = crate::exec::decode_graph_snapshot_bytes(&kgrf_bytes).expect("kgrf dec");
        acc = acc.wrapping_add(g.edges.len());
    }
    let kgrf_dec_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / 16.0;

    // 9. Lithify SIMD C/C++ comment stripper throughput (~256 KiB realistic C++23 source).
    let cpp_unit = concat!(
        "// Header comment with copyright and explanation\n",
        "#include <vector>\n",
        "#include \"engine/core_math.hpp\" // inline comment\n",
        "namespace kaon::simd {\n",
        "/* Multi-line block comment explaining SIMD lane layout\n",
        " * across AVX2 and NEON targets without fall-through */\n",
        "constexpr int kStride = 1'024;\n",
        "inline double compute_weight(const char* tag, int n) {\n",
        "    const char* raw = R\"delim(hello // not a comment /* nope */)delim\";\n",
        "    double sum = 0.0; // accumulate weighted terms\n",
        "    for (int i = 0; i < n; ++i) { sum += static_cast<double>(i) * 1.5e-2; }\n",
        "    return tag && raw ? sum : 0.0;\n",
        "}\n",
        "} // namespace kaon::simd\n",
    );
    let mut cpp_buf = Vec::with_capacity(262_144);
    while cpp_buf.len() < 262_144 {
        cpp_buf.extend_from_slice(cpp_unit.as_bytes());
    }
    let t0 = Instant::now();
    for _ in 0..16 {
        let len = crate::lithify::strip_comments_bench(&cpp_buf).unwrap_or(0);
        acc = acc.wrapping_add(len);
    }
    let lithify_strip_mibs = ((cpp_buf.len() * 16) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    // 10. Binary KLOG v6 zero-copy decode (1,000 log entries).
    let mut bench_log = std::collections::HashMap::with_capacity(1000);
    for i in 0..1000usize {
        bench_log.insert(
            format!("obj/mod_{}/unit_{i:04}.o", i / 50),
            crate::exec::LogEntry {
                start_ms: (i as u64) * 10,
                end_ms: (i as u64) * 10 + 120,
                mtime_ns: 1_700_000_000_000 + i as u64,
                cmd_hash: 0x517c_c1b7_2722_0a95u64.wrapping_mul(i as u64 + 1),
                content_hash: 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(i as u64 + 7),
            },
        );
    }
    let klog_bytes = crate::exec::encode_build_log_v6(&bench_log);
    let t0 = Instant::now();
    for _ in 0..32 {
        let view = crate::exec::decode_build_log_view(&klog_bytes).expect("klog view");
        acc = acc.wrapping_add(view.len());
    }
    let klog_view_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / 32.0;

    // 11. Cascading-SIMD Shuriken/Ninja parser (500-edge build.shuriken).
    let mut shuriken_src = String::with_capacity(96 * 1024);
    shuriken_src.push_str("cxx = clang++\ncxxflags = -O3 -std=c++23 -Wall\nrule cxx\n  command = $cxx $cxxflags -c $in -o $out\n  description = CXX $out\n  deps = gcc\n  depfile = $out.d\n");
    for i in 0..500usize {
        shuriken_src.push_str(&format!(
            "build obj/m{}/u_{i:03}.o: cxx src/m{}/u_{i:03}.cpp | inc/common.hpp\n",
            i / 25,
            i / 25
        ));
    }
    let t0 = Instant::now();
    for _ in 0..8 {
        let n = crate::exec::parse_build_str_bench(&shuriken_src).unwrap_or(0);
        acc = acc.wrapping_add(n);
    }
    let shuriken_parse_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / 8.0;

    if as_json {
        println!(
            "{:#}",
            json!({
                "isa": isa,
                "simd_find_byte_gibs": (find_gibs * 100.0).round() / 100.0,
                "simd_match_len_gibs": (match_gibs * 100.0).round() / 100.0,
                "fastcdc_mibs": (cdc_mibs * 10.0).round() / 10.0,
                "fastcdc_chunks": cdc_chunks,
                "kcas_fast_enc_mibs": (fast_enc_mibs * 10.0).round() / 10.0,
                "kcas_fast_dec_mibs": (fast_dec_mibs * 10.0).round() / 10.0,
                "kcas_fast_ratio": (fast_ratio * 100.0).round() / 100.0,
                "kcas_deep_enc_mibs": (deep_enc_mibs * 10.0).round() / 10.0,
                "kcas_deep_dec_mibs": (deep_dec_mibs * 10.0).round() / 10.0,
                "kcas_deep_ratio": (deep_ratio * 100.0).round() / 100.0,
                "trigram_build_200_us": (tri_build_us * 10.0).round() / 10.0,
                "trigram_query_us": (tri_query_us * 10.0).round() / 10.0,
                "trigram_hits": hits,
                "tarjan_scc_200_us": (tarjan_us * 10.0).round() / 10.0,
                "tarjan_cycles": arch.cycles.len(),
                "kdep_v4_ratio": (kdep_ratio * 100.0).round() / 100.0,
                "kdep_v4_dec_20k_us": (kdep_dec_us * 10.0).round() / 10.0,
                "kdep_v4_view_20k_us": (kdep_view_us * 10.0).round() / 10.0,
                "kgrf_v3_dec_500_us": (kgrf_dec_us * 10.0).round() / 10.0,
                "lithify_strip_mibs": (lithify_strip_mibs * 10.0).round() / 10.0,
                "klog_v6_view_1k_us": (klog_view_us * 10.0).round() / 10.0,
                "shuriken_parse_500_us": (shuriken_parse_us * 10.0).round() / 10.0,
                "checksum": acc
            })
        );
    } else {
        println!("{} Kaon Hardware Benchmark (active SIMD ISA: {isa})", paint("BENCH:", 36));
        println!("  SIMD find_byte      : {find_gibs:6.2} GiB/s");
        println!("  SIMD match_len      : {match_gibs:6.2} GiB/s");
        println!("  FastCDC 4x-unrolled : {cdc_mibs:6.1} MiB/s ({cdc_chunks} chunks / 2 MiB)");
        println!("  KCAS v3 Fast (LZ77) : enc {fast_enc_mibs:6.1} MiB/s | dec {fast_dec_mibs:6.1} MiB/s | ratio {fast_ratio:.2}x");
        println!("  KCAS v3 Deep (rANS8): enc {deep_enc_mibs:6.1} MiB/s | dec {deep_dec_mibs:6.1} MiB/s | ratio {deep_ratio:.2}x");
        println!("  TrigramIndex (200f) : build {tri_build_us:6.1} us | query {tri_query_us:5.2} us ({hits} hits)");
        println!("  Tarjan SCC (200f)   : {tarjan_us:6.1} us ({} cycle(s))", arch.cycles.len());
        println!("  KDEP v4 (20k edges) : ratio {kdep_ratio:5.2}x | par-dec {kdep_dec_us:6.1} us | zero-copy {kdep_view_us:5.1} us");
        println!("  KGRF v3 (500 edges) : par-dec {kgrf_dec_us:6.1} us");
        println!("  Lithify SIMD strip  : {lithify_strip_mibs:6.1} MiB/s");
        println!("  KLOG v6 (1k entries): zero-copy {klog_view_us:5.1} us");
        println!("  Shuriken SIMD parse : 500 edges in {shuriken_parse_us:6.1} us [chk={acc}]");
    }
    Ok(0)
}

fn is_c_cpp_source(p: &str) -> bool {
    let ext = p.rsplit('.').next().unwrap_or("");
    matches!(ext, "c" | "cc" | "cpp" | "cxx" | "C" | "mm")
}

/// Collects dirty & recently-churned file paths (normalized + basenames) from git when available.
fn collect_git_churn_paths(src_dir: &str) -> std::collections::HashSet<String> {
    let mut churn = std::collections::HashSet::new();
    let mut record = |raw_path: &str| {
        let norm = normalize(&slashes(raw_path.trim()));
        if !norm.is_empty() {
            churn.insert(norm.clone());
            churn.insert(crate::util::basename(&norm).to_string());
        }
    };
    if let Ok(out) = std::process::Command::new("git").args(["-C", src_dir, "status", "--porcelain"]).output() {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.len() > 3 {
                    let p = line[3..].trim();
                    let p = p.rsplit(" -> ").next().unwrap_or(p);
                    record(p);
                }
            }
        }
    }
    if let Ok(out) = std::process::Command::new("git")
        .args(["-C", src_dir, "log", "-n", "20", "--name-only", "--pretty=format:"])
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if !line.trim().is_empty() {
                    record(line);
                }
            }
        }
    }
    churn
}

/// `kaon optimize [-C BUILD_FOLDER | BUILD_FOLDER] [--json] [--apply] [--pch-limit N] [--unity-limit N]`
/// Closed-loop build optimizer: analyzes historical CPM timings, RSS peaks, zero-copy `.kaon_deps`
/// header fan-in, and git churn to recommend/generate Auto-PCH headers and cold-TU unity batches.
pub fn optimize_cmd(args: &[String]) -> Result<u8, String> {
    let mut build = String::new();
    let mut as_json = crate::is_agent_mode();
    let mut apply = false;
    let mut pch_limit: usize = 12;
    let mut unity_limit: usize = 16;
    let mut i = 0usize;
    while i < args.len() {
        if let Some(v) = crate::value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if let Some(v) = crate::value_of(args, &mut i, "--pch-limit")? {
            pch_limit = v.parse().map_err(|_| format!("optimize: invalid --pch-limit {v}"))?;
        } else if let Some(v) = crate::value_of(args, &mut i, "--unity-limit")? {
            unity_limit = v.parse().map_err(|_| format!("optimize: invalid --unity-limit {v}"))?;
        } else {
            match args[i].as_str() {
                "--json" => as_json = true,
                "--apply" => apply = true,
                "--help" | "-h" => {
                    println!("usage: kaon optimize [-C BUILD_FOLDER] [--json] [--apply] [--pch-limit N] [--unity-limit N]");
                    return Ok(0);
                }
                a if a.starts_with('-') => return Err(format!("optimize: unknown option {a}")),
                a if build.is_empty() => build = absolute(a),
                a => return Err(format!("optimize: unexpected argument {a}")),
            }
        }
        i += 1;
    }
    if build.is_empty() {
        build = absolute(".");
    }

    let build_file = ["build.shuriken", "build.ninja"]
        .iter()
        .copied()
        .find(|f| crate::util::is_file(&join(&build, f)))
        .ok_or_else(|| format!("optimize: no build.shuriken or build.ninja found in {build}"))?;

    let graph = crate::exec::load_graph_snapshot(&build, build_file)
        .map(Ok)
        .unwrap_or_else(|| crate::exec::parse_build_file(&build, build_file))?;
    let timings = crate::exec::TimingStore::load(&build);
    let cpm = graph.compute_critical_path(&timings);
    let raw_deps = crate::exec::load_deps_raw(&build);
    let header_fan = crate::exec::header_fan_in_from_deps(&raw_deps, &timings);

    let src_dir = crate::State::load(&build).map(|s| s.src).unwrap_or_else(|_| build.clone());
    let churn = collect_git_churn_paths(&src_dir);
    let is_churned = |p: &str| {
        let norm = normalize(&slashes(p));
        churn.contains(&norm) || churn.contains(crate::util::basename(&norm))
    };

    // 1. Critical-path bottlenecks (top 10 slowest zero-slack edges)
    let mut bottlenecks: Vec<(&str, u64, u64)> = cpm
        .critical_chain
        .iter()
        .map(|n| {
            let rss = timings.entries.get(&n.output).map(|t| t.peak_rss_mb).unwrap_or(0);
            (n.output.as_str(), n.duration_ms, rss)
        })
        .collect();
    bottlenecks.sort_by(|a, b| b.1.cmp(&a.1));
    bottlenecks.truncate(10);

    // 2. High-RSS targets (>= 256 MiB measured)
    let mut high_rss: Vec<(&str, u64, u64)> = timings
        .entries
        .iter()
        .filter(|(_, t)| t.peak_rss_mb >= 256)
        .map(|(k, t)| (k.as_str(), t.peak_rss_mb, t.duration_ms))
        .collect();
    high_rss.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    high_rss.truncate(10);

    // 3. Auto-PCH candidates: high fan-in (>= 3) stable C/C++ headers
    let pch_candidates: Vec<(String, usize, u64)> = header_fan
        .into_iter()
        .filter(|(h, fan, _)| *fan >= 3 && !is_churned(h))
        .take(pch_limit)
        .collect();

    // 4. Selective cold-TU unity candidates: non-critical (slack > 0), non-churned C/C++ TUs
    let slack_floor = cpm.makespan_ms / 5;
    let mut cold_tus: Vec<(String, String, u64, u64)> = Vec::new();
    for (idx, node) in cpm.nodes.iter().enumerate() {
        if node.slack_ms == 0 || node.slack_ms < slack_floor {
            continue;
        }
        let Some(edge) = graph.edges.get(idx) else { continue };
        let Some(src) = edge.inputs.first().filter(|p| is_c_cpp_source(p)) else { continue };
        if is_churned(src) {
            continue;
        }
        cold_tus.push((src.clone(), node.output.clone(), node.duration_ms, node.slack_ms));
    }
    cold_tus.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.2.cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));
    cold_tus.truncate(unity_limit);

    let mut applied_files: Vec<String> = Vec::new();
    let report_json = json!({
        "kaon": "optimize",
        "build_dir": build,
        "total_edges": cpm.total_edges as i64,
        "makespan_ms": cpm.makespan_ms as i64,
        "total_cpu_ms": cpm.total_cpu_ms as i64,
        "max_parallelism": (cpm.max_parallelism * 100.0).round() / 100.0,
        "critical_path_bottlenecks": bottlenecks.iter().map(|(o, ms, rss)| json!({
            "output": *o,
            "duration_ms": *ms as i64,
            "peak_rss_mb": *rss as i64,
        })).collect::<Vec<_>>(),
        "high_rss_targets": high_rss.iter().map(|(o, rss, ms)| json!({
            "output": *o,
            "peak_rss_mb": *rss as i64,
            "duration_ms": *ms as i64,
        })).collect::<Vec<_>>(),
        "auto_pch_candidates": pch_candidates.iter().map(|(h, fan, wms)| json!({
            "header": h,
            "fan_in": *fan as i64,
            "weighted_ms": *wms as i64,
        })).collect::<Vec<_>>(),
        "cold_unity_candidates": cold_tus.iter().map(|(s, o, ms, slack)| json!({
            "source": s,
            "output": o,
            "duration_ms": *ms as i64,
            "slack_ms": *slack as i64,
        })).collect::<Vec<_>>(),
    });

    if apply {
        let kaon_dir = join(&build, ".kaon");
        mkdir(&kaon_dir)?;
        if !pch_candidates.is_empty() {
            let pch_path = join(&kaon_dir, "auto_pch.h");
            let mut pch = String::from("// Auto-generated by `kaon optimize --apply` — high-fan-in stable headers\n#pragma once\n");
            for (h, fan, _) in &pch_candidates {
                pch.push_str(&format!("#include \"{h}\" // fan-in: {fan}\n"));
            }
            fs::write(&pch_path, pch).map_err(|e| format!("can't write {pch_path}: {e}"))?;
            applied_files.push(pch_path);
        }
        let plan_path = join(&kaon_dir, "optimize_plan.json");
        fs::write(&plan_path, format!("{report_json:#}\n")).map_err(|e| format!("can't write {plan_path}: {e}"))?;
        applied_files.push(plan_path);
    }

    if as_json {
        let mut out = report_json;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("applied".into(), json!(apply));
            obj.insert("applied_files".into(), json!(applied_files));
        }
        println!("{out:#}");
    } else {
        println!(
            "{} {} edges | makespan {} ms | CPU {} ms | max parallelism {:.2}x",
            paint("OPTIMIZE:", 36),
            cpm.total_edges,
            cpm.makespan_ms,
            cpm.total_cpu_ms,
            cpm.max_parallelism
        );
        if !bottlenecks.is_empty() {
            println!("  Critical-path bottlenecks:");
            for (o, ms, rss) in bottlenecks.iter().take(5) {
                if *rss > 0 {
                    println!("    {ms:>6} ms  ({rss} MiB)  {o}");
                } else {
                    println!("    {ms:>6} ms  {o}");
                }
            }
        }
        if !high_rss.is_empty() {
            println!("  High-RSS targets (RAM-aware scheduler active):");
            for (o, rss, ms) in high_rss.iter().take(5) {
                println!("    {rss:>5} MiB  ({ms} ms)  {o}");
            }
        }
        if !pch_candidates.is_empty() {
            println!("  Auto-PCH candidates ({} stable high-fan-in headers):", pch_candidates.len());
            for (h, fan, wms) in pch_candidates.iter().take(8) {
                println!("    fan-in {fan:>4}  ({wms} ms impact)  {h}");
            }
        }
        if !cold_tus.is_empty() {
            println!("  Cold-TU unity batch candidates ({} high-slack TUs):", cold_tus.len());
            for (s, _, ms, slack) in cold_tus.iter().take(8) {
                println!("    slack {slack:>6} ms  ({ms} ms)  {s}");
            }
        }
        if apply {
            for f in &applied_files {
                println!("  {} {f}", paint("Wrote", 32));
            }
        } else if !pch_candidates.is_empty() || !cold_tus.is_empty() {
            println!("  Run `kaon optimize -C {build} --apply` to materialize .kaon/auto_pch.h and .kaon/optimize_plan.json");
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimize_cmd_analyzes_and_applies_plan() {
        let dir = normalize(&slashes(&format!(
            "{}/kaon_opt_test_{}",
            std::env::temp_dir().display(),
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();

        let ninja = "\
rule cxx
  command = clang++ -c $in -o $out
  deps = gcc
  depfile = $out.d
rule link
  command = clang++ $in -o $out
build obj/hot.o: cxx src/hot.cpp
build obj/cold1.o: cxx src/cold1.cpp
build obj/cold2.o: cxx src/cold2.cpp
build obj/cold3.o: cxx src/cold3.cpp
build app: link obj/hot.o obj/cold1.o obj/cold2.o obj/cold3.o
default app
";
        fs::write(join(&dir, "build.shuriken"), ninja).unwrap();

        let mut timings = crate::exec::TimingStore::default();
        timings.record("obj/hot.o", 2000, 512);
        timings.record("obj/cold1.o", 100, 64);
        timings.record("obj/cold2.o", 120, 64);
        timings.record("obj/cold3.o", 80, 64);
        timings.record("app", 500, 1024);
        timings.save(&dir);

        let mut deps = std::collections::HashMap::new();
        for o in ["obj/hot.o", "obj/cold1.o", "obj/cold2.o", "obj/cold3.o"] {
            deps.insert(
                o.to_string(),
                crate::exec::DepsEntry {
                    mtime_ns: 100,
                    deps: vec!["include/core.hpp".into(), "include/vec.hpp".into()],
                    env: Vec::new(),
                    shadows: Vec::new(),
                },
            );
        }
        crate::exec::save_deps_db(&dir, &deps).unwrap();

        let code = optimize_cmd(&["-C".into(), dir.clone(), "--json".into(), "--apply".into()]).unwrap();
        assert_eq!(code, 0);

        let pch = fs::read_to_string(join(&dir, ".kaon/auto_pch.h")).expect("auto_pch.h written");
        assert!(pch.contains("#include \"include/core.hpp\""));
        assert!(pch.contains("#include \"include/vec.hpp\""));

        let plan_txt = fs::read_to_string(join(&dir, ".kaon/optimize_plan.json")).expect("optimize_plan.json written");
        let plan: crate::json::Value = crate::json::from_str(&plan_txt).expect("valid plan json");
        assert_eq!(plan["makespan_ms"].as_i64(), Some(2500));
        assert_eq!(plan["auto_pch_candidates"].as_array().map(|a| a.len()), Some(2));
        assert_eq!(plan["cold_unity_candidates"].as_array().map(|a| a.len()), Some(3));
        assert_eq!(plan["high_rss_targets"].as_array().map(|a| a.len()), Some(2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumable_kidx_cpp23_modules_concepts_deducing_this_and_header_contexts() {
        let dir = normalize(&slashes(&format!(
            "{}/kaon_ide_parity_{}",
            std::env::temp_dir().display(),
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();

        let mod_file = join(&dir, "math.cppm");
        let hdr_file = join(&dir, "types.hpp");
        let main_file = join(&dir, "main.cpp");

        fs::write(
            &mod_file,
            "export module math;\n\
             export template<typename T>\n\
             concept Numeric = true;\n\
             export struct Vec {\n\
                 auto scale(this auto&& self, int factor) { return factor; }\n\
             };\n",
        )
        .unwrap();
        fs::write(&hdr_file, "struct SharedCfg { int value; };\n").unwrap();
        fs::write(
            &main_file,
            "import math;\n#include \"types.hpp\"\nint main() { Vec v; return v.scale(3); }\n",
        )
        .unwrap();

        // First index pass persists KCAS-v3 `.kaon/index.kidx`
        let mut ws1 = CppWorkspaceIndex::new(&dir);
        let st1 = ws1.index_workspace_resumable(true);
        assert_eq!(st1.total_files, 3);
        assert_eq!(st1.reindexed_files, 3);
        assert_eq!(st1.total_modules, 1);
        assert!(st1.persisted_bytes > 0);
        assert!(ws1.module_map.contains_key("math"));
        assert!(!ws1.find_definitions("Numeric", &mod_file).is_empty());
        // C++23 `deducing this` parameter stripped from call-site inlay hint params -> `["factor"]`
        let scale = ws1.find_definitions("scale", &mod_file);
        assert_eq!(scale[0].params, vec!["factor".to_string()]);
        // Non-self-contained header context auto-detected from `main.cpp`
        assert_eq!(ws1.header_contexts_for(&hdr_file), vec![main_file.clone()]);

        // Second index pass resumes from `.kaon/index.kidx` and reuses all 3 unchanged files!
        let mut ws2 = CppWorkspaceIndex::new(&dir);
        let st2 = ws2.index_workspace_resumable(true);
        assert_eq!(st2.reused_files, 3);
        assert_eq!(st2.reindexed_files, 0);
        assert_eq!(ws2.module_map.get("math"), Some(&mod_file));

        let _ = fs::remove_dir_all(&dir);
    }
}
