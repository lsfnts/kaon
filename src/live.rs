//! Checks a file with Clang while it's edited. The headers at its start are compiled once and kept, so that after an edit
//! only the file itself is parsed. One run gives the errors, and the types of what the file declares: Clang writes its
//! syntax tree, which can have gigabytes, and only what is needed of it is kept while it's read. GCC can check a file in
//! the same way, without the types.

use crate::clang_sema::SemaSymbol;
use crate::cpp_index::{OpenFile, path_key};
use crate::exec::parse_gcc_depfile;
use crate::json;
use crate::json::Value as Json;
use crate::util::{mkdir, program_path, slashes};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// How to call a compiler for a file, without the file.
#[derive(Clone, Debug, Default)]
pub struct CheckCmd {
    pub compiler: String,
    pub is_gcc: bool,
    pub args: Vec<String>,
    pub cwd: String,
    /// For `-x`.
    pub lang: &'static str,
    /// Files that it reads from copies, as an editor has them: where they are, and the copies.
    pub copies: Vec<(String, String)>,
}

impl CheckCmd {
    pub fn command(&self) -> Command {
        let mut c = Command::new(program_path(&self.compiler));
        c.args(&self.args).arg("-fdiagnostics-color=never").env("LC_ALL", "C");
        if !self.cwd.is_empty() {
            c.current_dir(&self.cwd);
        }
        c
    }

    /// Uses these compiled modules, by their names, instead of those that the project has.
    pub fn add_modules(&mut self, modules: &[(String, String)]) {
        for (name, file) in modules {
            let arg = format!("-fmodule-file={name}=");
            self.args.retain(|a| !a.starts_with(&arg));
            self.args.push(arg + file);
        }
    }

    pub fn add_copies(&mut self, o: &Overlay) {
        self.args.extend(["-ivfsoverlay".into(), o.list.clone()]);
        self.copies.extend(o.copies.iter().cloned());
    }

    /// For the headers of a file, where its modules don't matter.
    fn without_modules(&self) -> CheckCmd {
        let mut c = self.clone();
        c.args.retain(|a| !a.starts_with("-fmodule-") && !a.starts_with("-fprebuilt-module"));
        c
    }
}

/// Stops a check.
#[derive(Default)]
pub struct Stop {
    pub check: AtomicBool,
    /// Also while headers are compiled, which another edit of the file needs as well.
    pub headers: AtomicBool,
}

/// Lets Clang read files as an editor has them.
pub struct Overlay {
    list: String,
    copies: Vec<(String, String)>,
}

struct WrittenOverlay {
    order: Vec<String>,
    pinned: std::collections::HashMap<String, usize>,
}

static WRITTEN: Mutex<Option<WrittenOverlay>> = Mutex::new(None);
const OVERLAY_KEEP: usize = 100;

fn evict_unpinned_overlays(w: &mut WrittenOverlay, keep: usize) {
    let mut i = 0;
    while w.order.len() > keep && i < w.order.len() {
        if w.pinned.get(&w.order[i]).copied().unwrap_or(0) == 0 {
            let path = w.order.remove(i);
            let _ = std::fs::remove_file(path);
        } else {
            i += 1;
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        let mut guard = WRITTEN.lock().unwrap();
        if let Some(w) = guard.as_mut() {
            for p in std::iter::once(&self.list).chain(self.copies.iter().map(|(_, c)| c)) {
                if let Some(cnt) = w.pinned.get_mut(p) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        w.pinned.remove(p);
                    }
                }
            }
            evict_unpinned_overlays(w, OVERLAY_KEEP);
        }
    }
}

/// Writes copies of the files, which have the names of their contents and stay as they are.
pub fn overlay(files: &[OpenFile]) -> Option<Overlay> {
    if files.is_empty() {
        return None;
    }
    let dir = format!("{}/open", folder()?);
    let mut guard = WRITTEN.lock().unwrap();
    let w = guard.get_or_insert_with(|| WrittenOverlay {
        order: Vec::new(),
        pinned: std::collections::HashMap::new(),
    });
    let mut keep = |text: &str| -> Option<String> {
        let path = format!("{dir}/{:016x}", crate::cas::khash64(text.as_bytes()));
        w.order.retain(|p| *p != path);
        if !std::path::Path::new(&path).is_file() {
            mkdir(&dir).ok()?;
            std::fs::write(&path, text).ok()?;
        }
        w.order.push(path.clone());
        Some(path)
    };
    let mut copies = files.iter().map(|f| Some((f.path.clone(), keep(&f.text)?))).collect::<Option<Vec<_>>>()?;
    copies.sort();
    let one = |(path, copy): &(String, String)| json!({"type": "file", "name": path.clone(), "external-contents": copy.clone()});
    let roots: Vec<Json> = copies.iter().map(one).collect();
    let by_case = if cfg!(windows) { "false" } else { "true" };
    let list = json!({"version": 0, "case-sensitive": by_case, "use-external-names": "false", "roots": roots});
    let list = keep(&list.to_string())?;
    for p in std::iter::once(&list).chain(copies.iter().map(|(_, c)| c)) {
        *w.pinned.entry(p.clone()).or_insert(0) += 1;
    }
    evict_unpinned_overlays(w, OVERLAY_KEEP.max(copies.len() + 1));
    Some(Overlay { list, copies })
}

/// What a check found out.
pub struct Checked {
    /// Whether Clang succeeded, and what it said. The file is `<stdin>` there.
    pub ok: bool,
    pub messages: String,
    pub symbols: Vec<SemaSymbol>,
    /// All macros at the end of the file, as `#define` lines.
    pub macros: String,
}

struct Ran<T> {
    ok: bool,
    err: String,
    out: T,
}

/// Runs a program, and stops it when `cancel` is set, which gives `None`.
fn run<T: Send>(
    cmd: &mut Command,
    input: &str,
    cancel: &AtomicBool,
    read: impl FnOnce(&mut BufReader<ChildStdout>) -> T + Send,
) -> std::io::Result<Option<Ran<T>>> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();
    std::thread::scope(|s| {
        s.spawn(move || stdin.write_all(input.as_bytes()));
        let err = s.spawn(move || {
            let mut v = Vec::new();
            let _ = stderr.read_to_end(&mut v);
            String::from_utf8_lossy(&v).replace("\r\n", "\n")
        });
        let out = s.spawn(move || {
            let r = read(&mut stdout);
            // It would wait for somebody to read the rest.
            let _ = std::io::copy(&mut stdout, &mut std::io::sink());
            r
        });
        let mut stopped = false;
        let status = loop {
            if cancel.load(Ordering::Relaxed) && !stopped {
                stopped = true;
                let _ = child.kill();
            }
            if let Some(s) = child.try_wait()? {
                break s;
            }
            std::thread::sleep(Duration::from_millis(4));
        };
        let (err, out) = (err.join().unwrap(), out.join().unwrap());
        Ok((!stopped).then_some(Ran { ok: status.success(), err, out }))
    })
}

fn read_text(r: &mut BufReader<ChildStdout>) -> String {
    let mut v = Vec::new();
    let _ = r.read_to_end(&mut v);
    String::from_utf8_lossy(&v).replace("\r\n", "\n")
}

/// With KAON_DEBUG, says how long something took.
pub fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    static ON: OnceLock<bool> = OnceLock::new();
    let start = std::time::Instant::now();
    let r = f();
    let ms = start.elapsed().as_millis();
    if ms > 0 && *ON.get_or_init(|| std::env::var("KAON_DEBUG").is_ok()) {
        eprintln!("{ms:>6} ms  {what}");
    }
    r
}

/// What a program prints. `None` if it can't run, or if `cancel` was set before the end.
pub fn output_of(cmd: &mut Command, cancel: &AtomicBool) -> Option<String> {
    Some(run(cmd, "", cancel, read_text).ok()??.out)
}

// ---------------------------------------------------------------------------
// The start of a file, with its headers
// ---------------------------------------------------------------------------

/// A file in two parts. Both have the lines where they were: those of the other part are empty.
#[derive(Debug, PartialEq)]
struct Split {
    head: String,
    body: String,
}

/// Whether the line is `module;`.
fn is_fragment(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or(line);
    code.strip_prefix("module").is_some_and(|r| r.trim() == ";")
}

/// Whether a line declares or imports a module.
fn is_module(line: &str) -> bool {
    let l = line.trim_start();
    let l = l.strip_prefix("export").map_or(l, str::trim_start);
    ["module", "import"].iter().any(|w| l.strip_prefix(w).is_some_and(|r| r.starts_with([' ', ';', ':', '<', '"'])))
}

/// What a preprocessor line does: its name and what follows.
fn directive(line: &str) -> Option<(&str, &str)> {
    let l = line.trim_start().strip_prefix('#')?.trim_start();
    let end = l.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(l.len());
    Some((&l[..end], l[end..].trim()))
}

/// The part before the first code has only comments and preprocessor lines, and `module;`, which stays in the body. It ends
/// where no `#if` is open, except for one around the whole file. Nothing if there is no `#include` in it.
fn split(text: &str) -> Option<Split> {
    // Each entry is a line, or several that `\` joins: where it starts and ends, and how many lines it has.
    let mut lines: Vec<(usize, usize, usize)> = Vec::new();
    let mut joined = false;
    let mut at = 0;
    for l in text.split_inclusive('\n') {
        let end = at + l.len();
        match lines.last_mut() {
            Some(last) if joined => (last.1, last.2) = (end, last.2 + 1),
            _ => lines.push((at, end, 1)),
        }
        joined = l.trim_end().ends_with('\\');
        at = end;
    }

    // The guard of a header: `#ifndef X`, `#define X`, and an `#endif` that is the last thing in the file.
    let mut depth = 0i32;
    let (mut directives, mut closed) = (Vec::new(), Vec::new());
    for (n, &(a, b, _)) in lines.iter().enumerate() {
        let Some((name, rest)) = directive(&text[a..b]) else { continue };
        directives.push((n, name, rest));
        depth += i32::from(name.starts_with("if")) - i32::from(name == "endif");
        if depth == 0 && name == "endif" {
            closed.push(n);
        }
    }
    let is_blank = |n: &usize| {
        let l = text[lines[*n].0..lines[*n].1].trim();
        l.is_empty() || l.starts_with("//")
    };
    let guard = match directives.as_slice() {
        [(n, "ifndef", x), (_, "define", y), ..]
            if x == y
                && (0..*n).all(|n| is_blank(&n) || !text[lines[n].0..lines[n].1].contains(';'))
                && closed.len() == 1
                && (closed[0] + 1..lines.len()).all(|n| is_blank(&n)) =>
        {
            Some(*n)
        }
        _ => None,
    };

    let base = i32::from(guard.is_some());
    let (mut depth, mut in_comment, mut end, mut includes, mut has_include) = (0, false, 0, false, false);
    let mut module = None;
    for (n, &(a, b, _)) in lines.iter().enumerate() {
        let mut l = text[a..b].trim();
        // Comments that start and end here, or go on.
        loop {
            if in_comment {
                let Some(i) = l.find("*/") else { l = ""; break };
                (l, in_comment) = (l[i + 2..].trim_start(), false);
            } else if let Some(rest) = l.strip_prefix("/*") {
                (l, in_comment) = (rest, true);
            } else {
                break;
            }
        }
        if l.is_empty() || l.starts_with("//") {
            continue;
        }
        // What comes before the module itself.
        if directives.first().is_none_or(|(first, ..)| *first > n) && module.is_none() && is_fragment(l) {
            module = Some(n);
            continue;
        }
        let Some((name, rest)) = directive(l) else { break };
        // The rest of the file may undo what a pragma did.
        if name == "pragma" && rest != "once" {
            break;
        }
        // A comment that goes on in the next line.
        if rest.rfind("/*").is_some_and(|i| !rest[i..].contains("*/")) {
            break;
        }
        includes |= name.starts_with("include");
        depth += i32::from(name.starts_with("if")) - i32::from(name == "endif");
        if depth < base && guard.is_none_or(|g| n > g) || depth == base && name.starts_with("el") {
            break;
        }
        if depth == base && guard != Some(n) {
            (end, has_include) = (n + 1, includes);
        }
    }
    if !has_include {
        return None;
    }

    let mut s = Split { head: String::new(), body: String::new() };
    for (n, &(a, b, count)) in lines.iter().enumerate() {
        let empty = "\n".repeat(count);
        if n >= end || module == Some(n) {
            s.body.push_str(&text[a..b]);
            if n < end {
                s.head.push_str(&empty);
            }
        } else if guard == Some(n) {
            // The end of the file has its `#endif`.
            s.body.push_str(&format!("#if 1{empty}"));
            s.head.push_str(&empty);
        } else {
            s.body.push_str(&empty);
            s.head.push_str(&text[a..b]);
        }
    }
    Some(s)
}

/// What a file on disk was like, to notice changes.
type Stamp = Option<(u64, SystemTime)>;

fn stamp(p: &str) -> Stamp {
    std::fs::metadata(p).ok().and_then(|m| Some((m.len(), m.modified().ok()?)))
}

/// The compiled start of a file.
struct Headers {
    source: String,
    pch: String,
    /// GCC doesn't compile headers with errors, but which files they come from is known.
    is_usable: bool,
    ok: bool,
    messages: String,
    macros: String,
    /// All files it was made from.
    files: Vec<(String, Stamp)>,
}

impl Headers {
    fn is_current(&self) -> bool {
        let is_there = !self.is_usable || stamp(&self.pch).is_some();
        is_there && self.files.iter().all(|(f, s)| s.is_some() && stamp(f) == *s)
    }
}

impl Drop for Headers {
    fn drop(&mut self) {
        for f in [&self.source, &self.pch] {
            let _ = std::fs::remove_file(f);
        }
    }
}

type Slot = Arc<Mutex<Option<Arc<Headers>>>>;

/// The last used ones are at the end. Those of big projects take 30 to 150 MB of the disk each.
static KEPT: Mutex<Vec<(u64, Slot)>> = Mutex::new(Vec::new());
/// Tests run at the same time, and share them.
const KEEP: usize = if cfg!(test) { 200 } else { 12 };

fn folder() -> Option<&'static str> {
    static FOLDER: OnceLock<Option<String>> = OnceLock::new();
    let make = || {
        // Tests always leave theirs behind.
        let (base, name, hours) = if cfg!(test) {
            (slashes(&std::env::temp_dir().to_string_lossy()), "kaon-test-headers-", 1)
        } else {
            (crate::lsp::user_dir().ok()?, "headers-", 48)
        };
        // Those that servers left behind which were stopped.
        let old = |e: &std::fs::DirEntry| {
            let time = e.metadata().and_then(|m| m.modified()).ok();
            e.file_name().to_string_lossy().starts_with(name)
                && time.and_then(|t| t.elapsed().ok()).is_some_and(|t| t > Duration::from_secs(hours * 3600))
        };
        for e in std::fs::read_dir(&base).into_iter().flatten().flatten().filter(old) {
            let _ = std::fs::remove_dir_all(e.path());
        }
        let dir = format!("{}/{name}{}", base.trim_end_matches('/'), std::process::id());
        mkdir(&dir).ok()?;
        Some(dir)
    };
    FOLDER.get_or_init(make).as_deref()
}

/// Deletes all that was kept.
pub fn forget_headers() {
    KEPT.lock().unwrap().clear();
    if let Some(d) = folder() {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn compile_headers(cmd: &CheckCmd, key: u64, head: &str, stop: &Stop) -> Option<Headers> {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let dir = folder()?;
    let _ = mkdir(dir);
    let name = format!("{dir}/{key:016x}-{}", COUNT.fetch_add(1, Ordering::Relaxed));
    let mut h = Headers {
        source: format!("{name}.hpp"),
        // GCC looks for this one, next to the source.
        pch: format!("{name}{}", if cmd.is_gcc { ".hpp.gch" } else { ".pch" }),
        is_usable: true,
        ok: false,
        messages: String::new(),
        macros: String::new(),
        files: Vec::new(),
    };
    std::fs::write(&h.source, head).ok()?;
    let started = SystemTime::now();
    let deps = format!("{name}.d");
    let lang = if cmd.lang.starts_with("c++") { "c++-header" } else { "c-header" };
    let (compiled, macros) = std::thread::scope(|s| {
        let compiled = s.spawn(|| {
            let mut c = cmd.command();
            c.args(["-MD", "-MF", &deps]);
            if !cmd.is_gcc {
                c.args(["-Xclang", "-fallow-pch-with-compiler-errors"]);
                if lang == "c++-header" {
                    c.arg("-fpch-instantiate-templates");
                }
            }
            run(c.args(["-x", lang, &h.source, "-o", &h.pch]), "", &stop.headers, |_| ())
        });
        let list = || run(cmd.command().args(["-E", "-dM", "-x", lang, &h.source]), "", &stop.headers, read_text);
        let macros = (!cmd.is_gcc).then(list);
        (compiled.join().unwrap(), macros)
    });
    let listed = std::fs::read_to_string(&deps).unwrap_or_default();
    let _ = std::fs::remove_file(&deps);
    let compiled = compiled.ok()??;
    h.is_usable = stamp(&h.pch).is_some();
    if !h.is_usable && (!cmd.is_gcc || listed.is_empty()) {
        return None;
    }
    // Clang says that it succeeded, as errors are allowed here.
    h.ok = compiled.ok && !compiled.err.contains(" error: ");
    h.messages = compiled.err.replace(&h.source, "<stdin>");
    if let Some(m) = macros {
        h.macros = m.ok()??.out;
    }
    let base = if cmd.cwd.is_empty() { String::new() } else { format!("{}/", cmd.cwd) };
    for f in parse_gcc_depfile(&listed) {
        let f = if std::path::Path::new(&f).is_absolute() { f } else { format!("{base}{f}") };
        let k = path_key(&f);
        if let Some((_, copy)) = cmd.copies.iter().find(|(path, _)| path_key(path) == k) {
            h.files.push((copy.clone(), stamp(copy)));
            continue;
        }
        let s = stamp(&f);
        // One that changed while the compiler was reading it isn't known.
        let s = s.filter(|(_, time)| *time < started || f.ends_with(".hpp") && slashes(&f) == slashes(&h.source));
        h.files.push((f, s));
    }
    Some(h)
}

fn headers_for(cmd: &CheckCmd, head: &str, stop: &Stop) -> Option<Arc<Headers>> {
    let key = crate::cas::khash64(format!("{cmd:?}\0{head}").as_bytes());
    let slot = {
        let mut kept = KEPT.lock().unwrap();
        let slot = match kept.iter().position(|(k, _)| *k == key) {
            Some(i) => kept.remove(i).1,
            None => Slot::default(),
        };
        kept.push((key, slot.clone()));
        if kept.len() > KEEP {
            kept.remove(0);
        }
        slot
    };
    // Others that need the same wait here.
    let mut slot = slot.lock().unwrap();
    if !timed("looking at the headers", || slot.as_ref().is_some_and(|h| h.is_current())) {
        *slot = timed("compiling the headers", || compile_headers(cmd, key, head, stop)).map(Arc::new);
    }
    slot.clone()
}

// ---------------------------------------------------------------------------
// The check
// ---------------------------------------------------------------------------

/// Checks `text` with Clang. `None` if it was stopped before the end.
pub fn check(cmd: &CheckCmd, text: &str, stop: &Stop) -> std::io::Result<Option<Checked>> {
    let cancel = &stop.check;
    // Clang takes only one compiled header, and those that it makes itself for `-fmodules` don't go together with it.
    let other = |a: &String| a == "-fmodules" || a.starts_with("-include-pch");
    if !cmd.args.iter().any(other)
        && let Some(s) = split(text)
        && let Some(h) = headers_for(&cmd.without_modules(), &s.head, stop)
    {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Some((r, macros)) = parse(cmd, &s.body, text, Some(&h), cancel)? else { return Ok(None) };
        // Something changed just now if it doesn't take the compiled headers, or a module was made with other headers.
        let refusals = ["precompiled", "PCH", "module file", "in different modules"];
        if r.ok || !refusals.iter().any(|m| r.err.contains(m)) {
            // Clang stops at a header that it can't find, and the rest makes no sense without it.
            let messages = if h.messages.contains(": fatal error: ") { h.messages.clone() } else { h.messages.clone() + &r.err };
            return Ok(Some(Checked { ok: h.ok && r.ok, messages, symbols: r.out, macros }));
        }
    }
    let r = parse(cmd, text, text, None, cancel)?;
    Ok(r.map(|(r, macros)| Checked { ok: r.ok, messages: r.err, symbols: r.out, macros }))
}

/// Since GCC 11. Before that, columns are bytes anyway.
const BYTE_COLUMNS: &str = "-fdiagnostics-column-unit=byte";

/// Whether a compiler takes `text`, and what it says about it. `None` if it was stopped before the end. With `keep`, GCC
/// compiles the headers only once.
pub fn messages(cmd: &CheckCmd, text: &str, stop: &Stop, keep: bool) -> std::io::Result<Option<(bool, String)>> {
    let plain = |cmd: &CheckCmd, text: &str| {
        let r = run(cmd.command().args(["-fsyntax-only", "-x", cmd.lang, "-"]), text, &stop.check, read_text)?;
        Ok(r.map(|r| (r.ok, r.err)))
    };
    if !cmd.is_gcc {
        return plain(cmd, text);
    }
    let (mut cmd, mut text) = (cmd.clone(), std::borrow::Cow::from(text));
    if let Some(lang) = cmd.lang.strip_suffix("-header") {
        // It doesn't read headers from here. As a source, it shouldn't say what is only wrong in one.
        cmd.lang = lang;
        cmd.args.push("-Wno-unused-function".into());
        let once = |l: &str| directive(l) == Some(("pragma", "once"));
        text = text.split_inclusive('\n').map(|l| if once(l) { "\n" } else { l }).collect::<String>().into();
    }
    let check = |cmd: &CheckCmd| {
        // It doesn't use compiled headers together with modules.
        if keep
            && !cmd.args.iter().any(|a| a.starts_with("-fmodule"))
            && !text.lines().any(is_module)
            && let Some(s) = split(&text)
            && let Some(h) = headers_for(cmd, &s.head, stop).filter(|h| h.is_usable)
        {
            if stop.check.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let mut c = cmd.command();
            c.args(["-fsyntax-only", "-Winvalid-pch", "-include", &h.source, "-x", cmd.lang, "-"]);
            let r = timed("checking the file with GCC", || run(&mut c, &s.body, &stop.check, read_text))?;
            let Some(r) = r else { return Ok(None) };
            // Else it says why it doesn't use them.
            if !r.err.contains(&h.pch) {
                return Ok(Some((h.ok && r.ok, h.messages.clone() + &r.err.replace(&h.source, "<stdin>"))));
            }
        }
        timed("checking the file with its headers with GCC", || plain(cmd, &text))
    };
    cmd.args.push(BYTE_COLUMNS.into());
    let r = check(&cmd)?;
    if r.as_ref().is_none_or(|(ok, said)| *ok || !said.contains(BYTE_COLUMNS)) {
        return Ok(r);
    }
    cmd.args.pop();
    check(&cmd)
}

/// Only what the file declares, for a single question: nothing is kept.
pub fn declarations(cmd: &CheckCmd, text: &str) -> Option<Vec<SemaSymbol>> {
    let mut c = cmd.command();
    c.args(["-fsyntax-only", "-Xclang", "-ast-dump=json", "-x", cmd.lang, "-"]);
    let read = |out: &mut BufReader<ChildStdout>| (!out.fill_buf().is_ok_and(<[u8]>::is_empty)).then(|| read_tree(out, text));
    run(&mut c, text, &AtomicBool::new(false), read).ok()??.out
}

/// `input` is `text`, or only its body, which comes after `headers`.
fn parse(
    cmd: &CheckCmd,
    input: &str,
    text: &str,
    headers: Option<&Headers>,
    cancel: &AtomicBool,
) -> std::io::Result<Option<(Ran<Vec<SemaSymbol>>, String)>> {
    let before = headers.map(|h| (h.source.replace(".hpp", ".macros"), &h.macros));
    let result = std::thread::scope(|s| {
        let macros = s.spawn(|| timed("macros", || {
            let mut c = cmd.command();
            if let Some((file, known)) = &before {
                if !input.lines().any(|l| directive(l).is_some_and(|(n, _)| matches!(n, "define" | "undef" | "include"))) {
                    return Ok(Some(known.to_string()));
                }
                // Each check has a file of its own, as several may run.
                let file = format!("{file}-{:?}", std::thread::current().id()).replace(['(', ')'], "");
                std::fs::write(&file, known)?;
                c.args(["-w", "-imacros", &file, "-E", "-dM", "-x", cmd.lang, "-"]);
                let r = run(&mut c, input, cancel, read_text);
                let _ = std::fs::remove_file(&file);
                return Ok(r?.map(|r| r.out));
            }
            Ok(run(c.args(["-E", "-dM", "-x", cmd.lang, "-"]), input, cancel, read_text)?.map(|r| r.out))
        }));
        let mut c = cmd.command();
        c.args(["-fsyntax-only", "-Xclang", "-ast-dump=json"]);
        if let Some(h) = headers {
            c.args(["-Xclang", "-fallow-pch-with-compiler-errors", "-include-pch", &h.pch]);
        }
        c.args(["-x", cmd.lang, "-"]);
        let what = if headers.is_some() { "checking the file" } else { "checking the file with its headers" };
        let r = timed(what, || run(&mut c, input, cancel, |out| read_tree(out, text)));
        let macros: std::io::Result<Option<String>> = macros.join().unwrap();
        Ok::<_, std::io::Error>((r?, macros?))
    })?;
    Ok(match result {
        (Some(r), Some(macros)) => Some((r, macros)),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// Clang's syntax tree
// ---------------------------------------------------------------------------

const DECLARATIONS: &[&str] = &[
    "VarDecl", "ParmVarDecl", "FieldDecl", "BindingDecl", "FunctionDecl", "CXXMethodDecl", "FunctionTemplateDecl",
    "TypeAliasDecl", "TypedefDecl", "ConceptDecl", "CXXRecordDecl", "ClassTemplateSpecializationDecl",
];
/// Those that a variable has its value from.
const VALUES: &[&str] =
    &["ConstantExpr", "IntegerLiteral", "FloatingLiteral", "CXXBoolLiteralExpr", "StringLiteral", "ImplicitCastExpr"];

#[derive(Default)]
struct Node {
    kind: Option<&'static str>,
    name: String,
    of_type: String,
    desugared: Option<String>,
    implicit: bool,
    /// Line and column in the file itself, from 1.
    place: Option<(usize, usize)>,
    placed: bool,
    finished: bool,
    /// The variable that has its value from here.
    value_of: Option<usize>,
}

enum Frame {
    Node(Node),
    Children,
    /// Where a node is, where it starts, and where it ends.
    Loc,
    Range,
    Begin,
    End,
    Type,
    Other,
}

/// A JSON string without its quotes.
fn unquote(v: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(v);
    if s.contains('\\') {
        return json::from_str::<Json>(&s).ok()?.as_str().map(String::from);
    }
    Some(s.strip_prefix('"')?.strip_suffix('"')?.to_string())
}

/// Adds the declaration to `out`, once all that is about it was read.
fn finish(n: &mut Node, lines: &[&str], out: &mut Vec<SemaSymbol>) {
    let (Some(kind), Some((line, col)), false) = (n.kind, n.place, n.finished) else { return };
    n.finished = true;
    if n.implicit || n.name.is_empty() || n.name.starts_with("__") {
        return;
    }
    let is_record = matches!(kind, "CXXRecordDecl" | "ClassTemplateSpecializationDecl");
    let qual_type = match kind {
        _ if !n.of_type.is_empty() => std::mem::take(&mut n.of_type),
        "ConceptDecl" => format!("concept {}", n.name),
        _ if is_record => format!("class {}", n.name),
        _ => return,
    };
    let text = lines.get(line - 1).copied().unwrap_or("");
    let is_auto = kind == "VarDecl" && ["auto ", "auto&", "auto*", "decltype(auto)"].iter().any(|a| text.contains(a));
    if kind == "VarDecl" {
        n.value_of = Some(out.len());
    }
    out.push(SemaSymbol {
        end_col: col - 1 + n.name.len(),
        name: std::mem::take(&mut n.name),
        kind: kind.to_string(),
        line: line - 1,
        col: col - 1,
        qual_type,
        desugared_type: n.desugared.take(),
        constexpr_val: None,
        is_auto,
        is_template_spec: kind == "ClassTemplateSpecializationDecl",
    });
}

/// Reads what `-ast-dump=json` writes, and gives what is declared in the file itself. Clang writes each value, and each
/// bracket, in a line of its own. A file and a line are only there where they are others than those before.
pub fn read_tree(input: &mut impl BufRead, text: &str) -> Vec<SemaSymbol> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<SemaSymbol> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let (mut in_main, mut line) = (true, 0usize);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if !input.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
            return out;
        }
        let l = buf.trim_ascii();
        let l = l.strip_suffix(b",").unwrap_or(l);
        match l.first() {
            Some(b'{') if l.len() == 1 => {
                let is_node = matches!(stack.last(), None | Some(Frame::Children));
                stack.push(if is_node { Frame::Node(Node::default()) } else { Frame::Other });
            }
            Some(b'}' | b']') => {
                if let Some(Frame::Node(mut n)) = stack.pop() {
                    finish(&mut n, &lines, &mut out);
                }
            }
            Some(b'"') => {
                let Some(end) = l[1..].iter().position(|b| *b == b'"') else { continue };
                let (key, value) = (&l[1..end + 1], l[end + 2..].strip_prefix(b":").unwrap_or_default().trim_ascii());
                if value == b"{" || value == b"[" {
                    let next = match (stack.last_mut(), key) {
                        (Some(Frame::Node(n)), b"inner") => {
                            finish(n, &lines, &mut out);
                            Frame::Children
                        }
                        (Some(Frame::Node(_)), b"loc") => Frame::Loc,
                        (Some(Frame::Node(_)), b"range") => Frame::Range,
                        (Some(Frame::Node(_)), b"type") => Frame::Type,
                        (Some(Frame::Range | Frame::Begin), b"begin" | b"spellingLoc" | b"expansionLoc") => Frame::Begin,
                        (Some(Frame::Range | Frame::End), b"end" | b"spellingLoc" | b"expansionLoc") => Frame::End,
                        (Some(Frame::Loc), b"spellingLoc" | b"expansionLoc") => Frame::Loc,
                        _ => Frame::Other,
                    };
                    stack.push(next);
                    continue;
                }
                let number = || std::str::from_utf8(value).ok().and_then(|v| v.parse::<usize>().ok());
                match (stack.last(), key) {
                    (Some(Frame::Loc | Frame::Begin | Frame::End), b"file") => in_main = matches!(value, b"\"<stdin>\"" | b"\"-\""),
                    (Some(Frame::Loc | Frame::Begin | Frame::End), b"line") => line = number().unwrap_or(line),
                    (Some(f @ (Frame::Loc | Frame::Begin)), b"col") => {
                        let is_loc = matches!(f, Frame::Loc);
                        let node = stack.iter_mut().rev().find_map(|f| if let Frame::Node(n) = f { Some(n) } else { None });
                        if let Some(n) = node.filter(|n| is_loc || !n.placed) {
                            n.placed |= is_loc;
                            n.place = number().filter(|c| in_main && line > 0 && *c > 0).map(|c| (line, c));
                        }
                    }
                    (Some(Frame::Type), b"qualType" | b"desugaredQualType") => {
                        let is_own = key == b"qualType";
                        let i = stack.len().wrapping_sub(2);
                        if let Some(Frame::Node(n)) = stack.get_mut(i)
                            && n.kind.is_some()
                        {
                            let v = unquote(value);
                            if is_own { n.of_type = v.unwrap_or_default() } else { n.desugared = v }
                        }
                    }
                    (Some(Frame::Node(_)), b"kind") => {
                        let is = |k: &&str| value.len() == k.len() + 2 && &value[1..value.len() - 1] == k.as_bytes();
                        let parent = stack.iter().rev().skip(1).find_map(|f| if let Frame::Node(n) = f { Some(n) } else { None });
                        let value_of = parent.and_then(|p| p.value_of).filter(|_| VALUES.iter().any(|k| is(k)));
                        if let Some(Frame::Node(n)) = stack.last_mut() {
                            (n.kind, n.value_of) = (DECLARATIONS.iter().find(|k| is(k)).copied(), value_of);
                        }
                    }
                    (Some(Frame::Node(_)), b"name" | b"isImplicit" | b"value") => {
                        let Some(Frame::Node(n)) = stack.last_mut() else { continue };
                        match key {
                            b"name" if n.kind.is_some() => n.name = unquote(value).unwrap_or_default(),
                            b"isImplicit" => n.implicit = value == b"true",
                            b"value" => {
                                if let Some(s) = n.value_of.and_then(|i| out.get_mut(i)).filter(|s| s.constexpr_val.is_none()) {
                                    let bare = || String::from_utf8_lossy(value).into_owned();
                                    s.constexpr_val = Some(unquote(value).unwrap_or_else(bare)).filter(|v| !v.is_empty());
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Results of an older text
// ---------------------------------------------------------------------------

/// Where the lines of `old` are in `new`, if all that changed is between two of them. `None` for lines that changed.
pub fn moved_lines<'a>(old: &'a str, new: &'a str) -> impl Fn(usize) -> Option<usize> + use<'a> {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let after = a[same..].iter().rev().zip(b[same..].iter().rev()).take_while(|(x, y)| x == y).count();
    move |line| {
        if line < same {
            Some(line)
        } else if line >= a.len() - after && line < a.len() {
            Some(line + b.len() - a.len())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(text: &str) -> Option<(String, String)> {
        let s = split(text)?;
        let count = |t: &str| t.matches('\n').count();
        assert_eq!(count(&s.body), count(text), "{text:?}");
        Some((s.head.trim().replace('\n', "|"), s.body.trim().replace('\n', "|")))
    }

    #[test]
    fn splits_after_the_headers() {
        let is = |text: &str, head: &str, body: &str| {
            assert_eq!(parts(text), Some((head.to_string(), body.to_string())), "{text:?}");
        };
        is("// c\n#include <a>\n\n#define B 1\nint x;\n", "// c|#include <a>||#define B 1", "int x;");
        is("/* c\n int */ #include <a>\nint x;\n", "/* c| int */ #include <a>", "int x;");
        is("#include <a>\n#define M(x) \\\n  x\nint x;\n", "#include <a>|#define M(x) \\|  x", "int x;");
        // Nothing is cut inside of `#if`.
        is("#include <a>\n#ifdef X\n#include <b>\n#endif\n#ifdef Y\nint y;\n#endif\n", "#include <a>|#ifdef X|#include <b>|#endif", "#ifdef Y|int y;|#endif");
        is("#include <a>\n#pragma pack(1)\n#include <b>\n", "#include <a>", "#pragma pack(1)|#include <b>");
        // The guard of a header.
        is("#ifndef H\n#define H\n#include <a>\nint x;\n#endif // H\n", "#define H|#include <a>", "#if 1|||int x;|#endif // H");
        is("#pragma once\n#include <a>\nint x;\n", "#pragma once|#include <a>", "int x;");
        // What comes before a module.
        is("// c\nmodule;\n#include <a>\nexport module m;\n", "// c||#include <a>", "module;||export module m;");
        is("#include <a>\nimport m;\n#include <b>\n", "#include <a>", "import m;|#include <b>");
        is("#include <a>\nmodule;\n", "#include <a>", "module;");
        assert_eq!(parts("export module m;\n#include <a>\n"), None);
        // It isn't one if something comes after it, or if it has another part.
        for no in [
            "int x;\n#include <a>\n",
            "#define A\nint x;\n",
            "#ifndef H\n#define H\n#include <a>\n#endif\nint x;\n#ifdef X\nint y;\n",
            "#ifdef X\n#include <a>\nint x;\n#endif\n",
        ] {
            let s = parts(no);
            assert!(s.as_ref().is_none_or(|(_, body)| !body.contains("#if 1")), "{no:?}: {s:?}");
        }
        assert_eq!(parts("#ifdef X\n#include <a>\nint x;\n#endif\n"), None);
    }

    #[test]
    fn lines_move_with_an_edit() {
        let at = |old: &str, new: &str, line: usize| moved_lines(old, new)(line);
        assert_eq!([0, 1, 2].map(|l| at("a\nb\nc\n", "a\nx\ny\nc\n", l)), [Some(0), None, Some(3)]);
        assert_eq!([0, 1, 2].map(|l| at("a\nb\nc\n", "a\nc\n", l)), [Some(0), None, Some(1)]);
        assert_eq!(at("a\na\n", "a\na\na\n", 1), Some(1));
        assert_eq!(at("a\n", "a\n", 5), None);
    }

    fn clang() -> Option<CheckCmd> {
        let compiler = crate::clang_sema::ClangToolchain::discover().clang_pp.clone()?;
        Some(CheckCmd { compiler, args: vec!["-std=c++23".into()], lang: "c++", ..Default::default() })
    }

    /// An empty folder for a test, where files can be written so that they are older than what comes next.
    fn folder_for(name: &str) -> (String, impl Fn(&str, &str)) {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-{name}-{}", std::process::id())).to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        let to = dir.clone();
        let write = move |f: &str, t: &str| {
            std::fs::write(format!("{to}/{f}"), t).unwrap();
            // One that is newer than the compiled headers isn't trusted.
            std::thread::sleep(Duration::from_millis(30));
        };
        (dir, write)
    }

    /// Whether headers in this folder are compiled and kept.
    fn is_kept(dir: &str) -> bool {
        let slots: Vec<Slot> = KEPT.lock().unwrap().iter().map(|(_, s)| s.clone()).collect();
        let is_of = |h: &Arc<Headers>| h.is_usable && h.files.iter().any(|(f, _)| slashes(f).starts_with(dir));
        slots.iter().any(|s| s.lock().unwrap().as_ref().is_some_and(is_of))
    }

    /// Files with modules use compiled headers, with the same result.
    #[test]
    fn modules_with_compiled_headers() {
        let Some(mut cmd) = clang() else { return };
        let (dir, write) = folder_for("live-modules");
        write("a.h", "#pragma once\n#include <string>\nstruct A { std::string s; int n; };\n");
        write("m.cppm", "module;\n#include \"a.h\"\nexport module m;\nexport int two() { return 2; }\nexport A make() { return {}; }\n");
        cmd.args.push(format!("-I{dir}"));
        let pcm = format!("{dir}/m.pcm");
        let mut c = cmd.command();
        c.args(["-x", "c++-module", "--precompile", &format!("{dir}/m.cppm"), "-o", &pcm]);
        output_of(&mut c, &AtomicBool::new(false)).unwrap();
        cmd.args.push("-fmodule-file=m=other.pcm".into());
        cmd.add_modules(&[("m".into(), pcm)]);
        assert!(cmd.args.iter().filter(|a| a.starts_with("-fmodule-file")).count() == 1);
        let stop = Stop::default();
        for (text, line) in [
            ("#include \"a.h\"\n#include <vector>\nimport m;\n\nauto a = make();\nint x = a.n + two() + nope;\n", 6),
            ("module;\n#include \"a.h\"\n\nexport module k;\nimport m;\nexport auto a = make();\nint x = a.n + two() + nope;\n", 7),
        ] {
            let with = check(&cmd, text, &stop).unwrap().unwrap();
            let (r, _) = parse(&cmd, text, text, None, &stop.check).unwrap().unwrap();
            assert!(is_kept(&dir));
            assert_eq!(with.messages.trim(), r.err.trim());
            assert!(with.messages.contains(&format!("<stdin>:{line}:")) && with.messages.matches("error:").count() == 1, "{}", with.messages);
            assert_eq!(with.symbols.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>(), r.out.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>());
            assert!(with.symbols.iter().any(|s| s.name == "a" && s.qual_type == "A"), "{:?}", with.symbols);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GCC says the same with compiled headers as without.
    #[test]
    fn gcc_with_compiled_headers() {
        if crate::util::which("g++").is_none() {
            return;
        }
        let (dir, write) = folder_for("live-gcc");
        let args = ["-std=c++20", "-Wall", "-Wextra"].map(String::from).into_iter().chain([format!("-I{dir}")]).collect();
        let mut cmd = CheckCmd { compiler: "g++".into(), is_gcc: true, args, lang: "c++", ..Default::default() };
        let stop = Stop::default();
        let both = |cmd: &CheckCmd, text: &str| {
            let [with, without] = [true, false].map(|keep| messages(cmd, text, &stop, keep).unwrap().unwrap());
            // Where a header was included from is told in another way.
            let own = |t: &str| t.lines().filter(|l| l.starts_with("<stdin>:")).collect::<Vec<_>>().join("\n");
            assert_eq!((with.0, own(&with.1)), (without.0, own(&without.1)));
            with
        };
        write("a.h", "#pragma once\n#include <vector>\nstruct A { int n; };\nstatic int own() { return 1; }\n");
        let text = "#include \"a.h\"\n#define N 1\n\nint f(std::vector<int> v) {\n  A a{N};\n  return a.n + own() + nope;\n}\n";
        let (ok, said) = both(&cmd, text);
        assert!(!ok && said.contains("<stdin>:6:24: error") && said.contains("<stdin>:4:24: warning: unused parameter"), "{said}");
        assert!(is_kept(&dir));
        assert!(both(&cmd, "#include \"a.h\"\nint x = own();\n").0);

        // A header with a mistake can't be compiled before. It's noticed when that is corrected.
        write("a.h", "#pragma once\n#include <vector>\nstruct A { int n; };\nstatic int own() { return nope; }\n");
        let (ok, said) = both(&cmd, "#include \"a.h\"\nint x = own();\n");
        assert!(!ok && said.contains("a.h:4:27: error"), "{said}");
        write("a.h", "#pragma once\nstruct A { int n; };\ninline int own() { return 1; }\n");
        assert_eq!(both(&cmd, "#include \"a.h\"\nint x = own();\n"), (true, String::new()));

        // A header, which GCC doesn't read from its input as such.
        cmd.lang = "c++-header";
        let (ok, said) = both(&cmd, "#pragma once\n#include \"a.h\"\nstatic int g() { return own(); }\n");
        assert!(ok && said.is_empty(), "{said}");
        let (ok, said) = both(&cmd, "#ifndef B_H\n#define B_H\n#include \"a.h\"\nint z = nope;\n#endif\n");
        assert!(!ok && said.contains("<stdin>:4:9: error"), "{said}");

        // It doesn't use them together with modules, and one of before GCC 11 doesn't know how to count columns.
        cmd.lang = "c++";
        let (ok, said) = both(&cmd, "#include \"a.h\"\nimport none;\n");
        assert!(!ok && said.contains("<stdin>:2:"), "{said}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clang reads a header as an editor has it.
    #[test]
    fn headers_that_are_not_saved() {
        let Some(mut cmd) = clang() else { return };
        let (dir, write) = folder_for("live-open");
        write("a.h", "#pragma once\nstruct A { int n; };\n");
        cmd.args.push(format!("-I{dir}"));
        let (text, stop) = ("#include \"a.h\"\n#include <vector>\nint f(A a) { return a.n; }\n", Stop::default());
        let messages_of = |cmd: &CheckCmd| check(cmd, text, &stop).unwrap().unwrap().messages.trim().to_string();
        assert_eq!(messages_of(&cmd), "");
        let with = |t: &str| {
            let mut c = cmd.clone();
            c.add_copies(&overlay(&[OpenFile::new(&format!("{dir}/a.h"), &t.into())]).unwrap());
            c
        };
        let edited = "#pragma once\nstruct A { int m; };\nint wrong = nope;\n";
        let said = messages_of(&with(edited));
        assert!(said.contains("a.h:3:13: error") && said.contains("<stdin>:3:23: error: no member named 'n'"), "{said}");
        assert!(overlay(&[]).is_none());
        // Without it, the one on disk counts.
        assert_eq!(messages_of(&cmd), "");

        // Saved, all is the same, and nothing is compiled again.
        let first = |cmd: &CheckCmd| headers_for(&cmd.without_modules(), &split(text).unwrap().head, &stop).unwrap();
        let before = first(&with(edited));
        write("a.h", edited);
        assert!(Arc::ptr_eq(&before, &first(&with(edited))));
        assert_eq!(messages_of(&with(edited)), said);
        assert_eq!(messages_of(&cmd), said);
        assert!(!Arc::ptr_eq(&before, &first(&with("#pragma once\nstruct A { int n; };\n"))));

        // Compiling headers stops if they aren't wanted any more.
        let stopped = Stop { check: AtomicBool::new(true), headers: AtomicBool::new(true) };
        assert!(check(&with("#pragma once\n#include <string>\n"), text, &stopped).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With the headers compiled before, everything is as without.
    #[test]
    fn the_same_with_compiled_headers() {
        let Some(mut cmd) = clang() else { return };
        let (dir, write) = folder_for("live");
        cmd.args.push(format!("-I{dir}"));
        let header = |t: &str| write("a.h", t);
        header("#pragma once\ntemplate<class T> struct Box { T value; };\nint hidden(int in_header);\n#define TWO 2\n");
        let never = Stop::default();
        let text = "#include \"a.h\"\n#include <vector>\n#define THREE 3\n\nstruct Own { int field; };\n#define FOUR (TWO + 2)\n\
                    constexpr int five = 5;\nint f(int p) {\n  auto b = Box<int>{TWO};\n  std::vector<long> v;\n  \
                    for (auto& e : v) p += int(e);\n  return b.value + p + nope;\n}\n";
        let with = check(&cmd, text, &never).unwrap().unwrap();
        let (r, macros) = parse(&cmd, text, text, None, &never.check).unwrap().unwrap();
        assert!(is_kept(&dir), "headers were compiled");
        let show = |s: &[SemaSymbol]| s.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>();
        assert_eq!(show(&with.symbols), show(&r.out));
        assert_eq!((with.ok, with.messages.trim()), (r.ok, r.err.trim()));
        assert!(!with.ok && with.messages.contains("<stdin>:12:"), "{}", with.messages);
        let sorted = |m: &str| {
            let mut v: Vec<_> = m.lines().map(String::from).collect();
            v.sort();
            v
        };
        assert_eq!(sorted(&with.macros), sorted(&macros));
        let find = |n: &str| with.symbols.iter().find(|s| s.name == n);
        assert!(find("b").is_some_and(|s| s.qual_type == "Box<int>" && s.is_auto && s.line == 8), "{:?}", find("b"));
        assert_eq!(find("five").and_then(|s| s.constexpr_val.as_deref()), Some("5"));
        assert!(find("field").is_some() && find("hidden").is_none() && find("in_header").is_none() && find("vector").is_none());

        // An edit of the header counts, and a mistake in it or a missing one is told.
        let ok = "#include \"a.h\"\nint x = TWO;\n";
        assert!(check(&cmd, ok, &never).unwrap().unwrap().ok);
        header("#pragma once\nint TWO;\nint y = nope;\n");
        let r = check(&cmd, ok, &never).unwrap().unwrap();
        assert!(!r.ok && r.messages.contains("a.h:3:9: error") && r.messages.contains("from <stdin>:1:"), "{}", r.messages);
        let r = check(&cmd, "\n#include \"kaon-none.h\"\nint x = nope;\n", &never).unwrap().unwrap();
        assert!(!r.ok && r.messages.contains("<stdin>:2:10: fatal error") && !r.messages.contains("nope"), "{}", r.messages);

        // A header is a file too.
        cmd.lang = "c++-header";
        header("#pragma once\nstruct A {};\n");
        let r = check(&cmd, "#ifndef B_H\n#define B_H\n#include \"a.h\"\nA a;\nint z = nope;\n#endif\n", &never).unwrap().unwrap();
        assert!(r.messages.contains("<stdin>:5:9: error") && r.messages.matches("error:").count() == 1, "{}", r.messages);
        assert!(r.symbols.iter().any(|s| s.name == "a" && s.line == 3));

        // One that isn't wanted any more stops.
        let stopped = Stop { check: AtomicBool::new(true), ..Default::default() };
        assert!(check(&cmd, ok, &stopped).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
