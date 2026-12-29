//! Kaon: configures projects with `kaon.build` or `meson.build` files, and builds them with Shuriken.

#[macro_use]
extern crate substrate_json;

mod backend;
mod cas;
mod clang_sema;
mod cmake_compat;
mod cmake_front;
mod ide_cli;
mod cpp_index;
mod cpp_modules;
mod daemon;
mod exec;
mod fmt;
#[cfg(test)]
mod fuzz;
mod funcs;
mod interp;
mod introspect;
mod json;
mod lithify;
mod live;
mod lsif;
mod lsp;
mod machine_file;
mod meson_compat;
mod options;
mod parse;
mod pgo;
mod profile;
mod progress;
mod project;
mod refactor;
mod runtimes;
mod runner;
mod rustc;
mod shadow;
mod simd;
mod toolchain;
mod util;
mod value;
mod versions;
mod watch_os;
mod worker;
mod xclang;

use interp::Interp;
use json::Value as Json;
use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal;
use std::process::ExitCode;
use std::rc::Rc;
use toolchain::{Cache, Machine};
use util::*;

const USAGE: &str = "\
usage: kaon [--agent | --human] [OPTION=VALUE...] [profile=NAME] [-j N] [-v] [-c] [TARGET...]

Global flags:
  --agent                       token-minimal, ANSI-free structured JSON output for LLM agents (auto-detected, or KAON_AGENT=1)
  --human, --no-agent           force human-readable terminal output even inside an agent harness (or KAON_AGENT=0)
  agent [COMMAND...]            print JSON capability/optimization guide, or run COMMAND in agent mode

From a project folder, this configures (into build/default or an option-named folder) and builds in-process.
Options are not remembered: keep defaults in custom.ini and named sets in profiles/NAME.ini. Build-folder
commands below also accept OPTION=VALUE to select which build folder they operate on.

Quick start:
  kaon                          build with default options
  kaon profile=release          build with a named profile in its own folder
  kaon unity=on                 build with an option override in its own folder
  kaon -c profile=release       clean that build
  kaon test profile=sanitize    build and run tests
  kaon profiles                 list built-in and project profiles
  kaon configure                list project and built-in options

Compare across commits (e.g. benchmarks):
  kaon --save before            build and copy outputs to build/saved/before (or any path with /)
  kaon --rev HEAD~3             build another commit without touching your checkout
  kaon test --rev HEAD~3        run tests from another commit

Build, test & watch:
  kaon setup [options] BUILD_FOLDER [SOURCE_FOLDER]
  kaon compile [-C BUILD_FOLDER] [-j N] [-v] [--cas] [--retrain] [--no-daemon] [--mem-limit MB] [--trace FILE] [--save NAME] [-t TOOL] [TARGET...]
  kaon test [-C BUILD_FOLDER] [--affected] [--since REF] [options] [TEST...]
  kaon configure [BUILD_FOLDER] [-Doption=value...]
  kaon clean [-C BUILD_FOLDER] [--dry-run]
  kaon watch [-C BUILD_FOLDER] [--test] [--affected] [--poll] [--interval MS] [--once]
  kaon daemon [start|stop|status] [-C BUILD_FOLDER]
  kaon ide [-C BUILD_FOLDER]    sync compile_commands.json & rust-project.json to project root

Build graph & diagnostics:
  kaon introspect [-C BUILD_FOLDER] [--targets|--buildoptions|--tests|--benchmarks|--projectinfo|--dependencies|--compilers|--buildsystem-files|--all]
  kaon graph [-C BUILD_FOLDER] [--format dot|mermaid|json] [--target NAME]
  kaon analyze [-C BUILD_FOLDER] [--json]
  kaon optimize [-C BUILD_FOLDER] [--json] [--apply]
  kaon diff BUILD_A BUILD_B [--json]
  kaon doctor [-C BUILD_FOLDER] [--strict] [--hygiene] [--repro] [--json]

C++ intelligence, architecture & refactoring:
  kaon index [SOURCE_DIR] [--stats] [--no-persist] [--json]
  kaon query <symbols|references|callgraph|includers|modules|search> [ARG] [SOURCE_DIR] [--json]
  kaon inspect <KIND> [FILE|DIR] [LINE:COL] [--workspace DIR]
      kinds: architecture, critical-path, hotpath, layout, includes, time, remarks, analyze,
             sema, macros, tidy, p1689, hover, symbols, references, tokens, inlay, links, modules, api-diff
  kaon refactor <rename OLD NEW | extract-var|extract-fn|inline-var|gen-def|pragma-once|implement-overrides|deducing-this|range-for> ... [--apply]
  kaon lint [FILE_OR_DIR...] [--json]
  kaon modularize HEADER [--module NAME] [--apply]
  kaon command [FILE | --configs | --switch NAME] [SOURCE_DIR] [--json]
  kaon scan [SOURCE_DIR] [--json]
  kaon lsif [SOURCE_DIR] [-o dump.lsif | --stdout]
  kaon lsp [--listen HOST:PORT | --connect HOST:PORT | --daemon [--port PORT]]

Formatting, cache, benchmark & toolchains:
  kaon fmt [--check] [--build-only] [--no-sort-includes] [FILE_OR_DIR...]
  kaon cache [stats [--json] | explain CMD... | gc | clear | -- CMD...]
  kaon bench [--json]           run live SIMD, FastCDC, KCAS v3, TrigramIndex & Tarjan SCC benchmarks
  kaon toolchain <xclang --target TRIPLE [options] | info [--json]>

setup options:
  -Doption=value         set a project or built-in option
  --buildtype TYPE       same as -Dbuildtype=TYPE
  --profile NAME         apply a profile (see `kaon profiles`; -D overrides it)
  --native-file FILE     compilers and options for this machine
  --cross-file FILE      compilers and options for another machine
  -Db_target=TRIPLE      build for a target of xclang, without a cross file (see `kaon toolchain info`)
  --wipe                 forget earlier options and probe results
  --clearcache           forget earlier probe results

test options:
  --suite NAME           only tests in this suite (repeatable)
  --no-suite NAME        exclude tests in this suite (repeatable)
  --setup NAME           apply a test setup registered with add_test_setup()
  --benchmark            run benchmarks instead of unit tests
  --list                 list tests without running them
  --no-rebuild           don't build first
  --failfast, -x         stop on first failure
  --repeat N             run each test N times
  --junit FILE           write a JUnit XML test report
  --json                 print machine-readable JSON results
  -j N                   number of tests to run in parallel
  -t FACTOR              multiply test timeouts (0 for no limit)
  -v                     show test output
  --print-errorlogs      show output of failed tests
";

static AGENT_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Returns true when `--agent` or `KAON_AGENT=1` is active (token-minimal, ANSI-free JSON output).
#[inline]
pub fn is_agent_mode() -> bool {
    AGENT_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Strips ANSI CSI and OSC escape sequences so compiler/tool diagnostics stay clean for agents.
pub fn strip_ansi(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b && i + 1 < b.len() {
            match b[i + 1] {
                b'[' => {
                    i += 2;
                    while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                        i += 1;
                    }
                    if i < b.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < b.len() && b[i] != 0x07 {
                        if b[i] == 0x1b && i + 1 < b.len() && b[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    if i < b.len() && b[i] == 0x07 {
                        i += 1;
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Keeps the tail of a long diagnostic/log within `max_bytes` on a UTF-8 char boundary.
pub fn tail_compact(s: &str, max_bytes: usize) -> String {
    let clean = strip_ansi(s);
    let trimmed = clean.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - max_bytes;
    while !trimmed.is_char_boundary(start) {
        start += 1;
    }
    format!("...[truncated {} bytes]...\n{}", start, &trimmed[start..])
}

pub fn paint(s: &str, color: u8) -> String {
    if is_agent_mode() {
        return s.to_string();
    }
    let on = std::io::stdout().is_terminal() || std::env::var("CLICOLOR_FORCE").is_ok_and(|v| v != "0");
    if on && std::env::var("NO_COLOR").is_err() { format!("\x1b[{color}m{s}\x1b[0m") } else { s.to_string() }
}

const AGENT_ENV_VARS: &[(&str, &str)] = &[
    ("CLAUDECODE", "claude-code"),
    ("CLAUDE_CODE", "claude-code"),
    ("CLAUDE_CODE_ENTRYPOINT", "claude-code"),
    ("ANTHROPIC_CLAUDE_CODE", "claude-code"),
    ("CODEX_CLI", "codex"),
    ("CODEX_SANDBOX", "codex"),
    ("OPENAI_CODEX", "codex"),
    ("GEMINI_CLI", "gemini-cli"),
    ("GEMINI_AGENT", "gemini"),
    ("GEMINI_WORKSPACE_DIR", "gemini"),
    ("CURSOR_AGENT", "cursor"),
    ("CURSOR_TRACE_ID", "cursor"),
    ("WINDSURF_AGENT", "windsurf"),
    ("CODEIUM_AGENT", "codeium"),
    ("AIDER_MODEL", "aider"),
    ("AIDER_CHAT_HISTORY_FILE", "aider"),
    ("CLINE_TASK_ID", "cline"),
    ("ROO_CODE", "roo-code"),
    ("OPENCODE", "opencode"),
    ("GOOSE_MODE", "goose"),
    ("AMP_CURRENT_THREAD_ID", "amp"),
    ("PITLANE_AGENT", "pitlane"),
    ("AI_AGENT", "ai-agent"),
    ("CODING_AGENT", "coding-agent"),
    ("LLM_AGENT", "llm-agent"),
];

fn env_is_truthy(val: &str) -> bool {
    let v = val.trim();
    !v.is_empty() && !v.eq_ignore_ascii_case("0") && !v.eq_ignore_ascii_case("false") && !v.eq_ignore_ascii_case("off")
}

fn env_is_explicit_false(val: &str) -> bool {
    let v = val.trim();
    v.eq_ignore_ascii_case("0") || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")
}

fn detect_agent_env_with<F: Fn(&str) -> Option<String>>(get_env: &F) -> Option<&'static str> {
    for &(var, name) in AGENT_ENV_VARS {
        if get_env(var).is_some_and(|v| env_is_truthy(&v)) {
            return Some(name);
        }
    }
    None
}

fn strip_agent_flag_with<F: Fn(&str) -> Option<String>>(
    raw: Vec<String>,
    get_env: F,
) -> (Vec<String>, bool, Option<&'static str>) {
    let mut cli_override: Option<bool> = None;
    let mut out = Vec::with_capacity(raw.len());
    let mut after_dd = false;
    for a in raw {
        if !after_dd && a == "--" {
            after_dd = true;
            out.push(a);
        } else if !after_dd && a == "--agent" {
            cli_override = Some(true);
        } else if !after_dd && (a == "--human" || a == "--no-agent") {
            cli_override = Some(false);
        } else {
            out.push(a);
        }
    }
    // Support `kaon agent <subcmd> ...` (force agent mode and run subcmd) as well as bare `kaon agent`.
    if out.first().map(String::as_str) == Some("agent") {
        if cli_override.is_none() {
            cli_override = Some(true);
        }
        if out.len() > 1 {
            out.remove(0);
        }
    }
    if let Some(flag) = cli_override {
        return (out, flag, if flag { Some("flag") } else { None });
    }
    if get_env("KAON_HUMAN").is_some_and(|v| env_is_truthy(&v)) {
        return (out, false, None);
    }
    if let Some(v) = get_env("KAON_AGENT") {
        if env_is_explicit_false(&v) {
            return (out, false, None);
        }
        if env_is_truthy(&v) {
            return (out, true, Some("KAON_AGENT"));
        }
    }
    if let Some(harness) = detect_agent_env_with(&get_env) {
        return (out, true, Some(harness));
    }
    (out, false, None)
}

fn strip_agent_flag(raw: Vec<String>) -> (Vec<String>, bool, Option<&'static str>) {
    strip_agent_flag_with(raw, |k| std::env::var(k).ok())
}

fn print_agent_guide() {
    let detected = detect_agent_env_with(&|k| std::env::var(k).ok()).unwrap_or("flag");
    println!(
        "{}",
        json!({
            "kaon": "agent",
            "version": env!("CARGO_PKG_VERSION"),
            "agent_mode": is_agent_mode(),
            "detected_by": detected,
            "flags": {
                "--agent": "force token-minimal JSON output (auto-detected in AI agent harnesses, or KAON_AGENT=1)",
                "--human": "force human-readable terminal output (or --no-agent, KAON_AGENT=0)",
            },
            "commands": {
                "build": "kaon [targets...] [-C BUILD] [-j N]",
                "configure": "kaon setup <build> [src] [-D opt=val] | kaon reconfigure [-C BUILD]",
                "test": "kaon test [-C BUILD] [filter] [--failfast] [--print-errorlogs]",
                "optimize": "kaon optimize [-C BUILD] [--apply] [--pch-limit N] [--unity-limit N]",
                "analyze": "kaon analyze [-C BUILD]",
                "doctor": "kaon doctor [-C BUILD]",
                "cache": "kaon cache stats",
                "query": "kaon query <deps|rdeps|why|path|targets> ...",
                "diff": "kaon diff <buildA> <buildB>",
                "lint": "kaon lint [-C BUILD]",
                "bench": "kaon bench",
            },
            "optimize_workflow": [
                "kaon optimize [-C BUILD] -- inspect critical-path bottlenecks, high-RSS targets, Auto-PCH & cold-TU unity candidates",
                "kaon optimize [-C BUILD] --apply -- generate Auto-PCH header and cold-TU unity batch recommendations",
                "kaon analyze [-C BUILD] -- full CPM critical-path and parallelism breakdown",
                "kaon cache stats -- KCAS and Lithify cache hit rates and disk usage",
                "kaon doctor [-C BUILD] -- toolchain, cache, and build health diagnostics",
            ],
        })
    );
}

fn maybe_inject_json(args: &mut Vec<String>) {
    if !is_agent_mode() || args.iter().any(|a| a == "--json" || a == "--help" || a == "-h") {
        return;
    }
    let auto_json = match args.first().map(String::as_str) {
        Some("bench" | "analyze" | "doctor" | "diff" | "index" | "query" | "lint" | "command" | "scan" | "optimize") => true,
        Some("cache") => args.get(1).map(String::as_str) == Some("stats"),
        Some("toolchain") => args.get(1).map(String::as_str) == Some("info"),
        _ => false,
    };
    if auto_json {
        args.push("--json".to_string());
    }
}

fn main() -> ExitCode {
    let (mut args, agent, _) = strip_agent_flag(std::env::args().skip(1).collect());
    if agent {
        AGENT_MODE.store(true, std::sync::atomic::Ordering::Relaxed);
        maybe_inject_json(&mut args);
    }
    // Reading nested expressions takes more stack than Windows gives the main thread.
    let job = std::thread::Builder::new().stack_size(64 << 20).spawn(move || dispatch(&args));
    match job.expect("can't start a thread").join() {
        Ok(Ok(code)) => ExitCode::from(code),
        Ok(Err(e)) => {
            if is_agent_mode() {
                eprintln!("{}", json!({"kaon": "error", "message": strip_ansi(&e)}));
            } else {
                eprintln!("{} {e}", paint("ERROR:", 31));
            }
            ExitCode::from(1)
        }
        Err(_) => ExitCode::from(2),
    }
}

fn dispatch(args: &[String]) -> Result<u8, String> {
    // These don't work on a build folder that could be found here.
    let others = ["agent", "setup", "diff", "fmt", "cache", "bench", "lsif", "lsp", "index", "query", "refactor", "lint", "modularize", "inspect", "command", "scan", "toolchain", "profiles", "regenerate", "exec", "copy", "--version", "-V", "--help", "-h", "help"];
    if args.first().is_some_and(|a| others.contains(&a.as_str())) {
        return command(args);
    }
    match project::resolve(args)? {
        project::Meaning::Run(args) => command(&args),
        project::Meaning::Done => Ok(0),
        project::Meaning::AsWritten => command(args),
    }
}

fn command(args: &[String]) -> Result<u8, String> {
    match args.first().map(String::as_str) {
        Some("setup") => setup(&args[1..]),
        Some("compile") => compile(&args[1..]),
        Some("test") => runner::test(&args[1..]),
        Some("configure") => configure(&args[1..]),
        Some("introspect") => introspect::introspect(&args[1..]),
        Some("graph") => introspect::graph(&args[1..]),
        Some("analyze") => introspect::analyze(&args[1..]),
        Some("diff") => introspect::diff(&args[1..]),
        Some("doctor") => introspect::doctor(&args[1..]),
        Some("clean") => introspect::clean(&args[1..]),
        Some("watch") => runner::watch(&args[1..]),
        Some("daemon") => daemon::daemon_cmd(&args[1..]),
        Some("ide") => runner::ide(&args[1..]),
        Some("fmt") => fmt::fmt_cmd(&args[1..]),
        Some("cache") => lithify::cache_cmd(&args[1..]),
        Some("lsif") => lsif::lsif_cmd(&args[1..]),
        Some("lsp") => lsp::run_lsp_cmd(&args[1..]),
        Some("index") => ide_cli::index_cmd(&args[1..]),
        Some("query") => ide_cli::query_cmd(&args[1..]),
        Some("refactor") => ide_cli::refactor_cmd(&args[1..]),
        Some("lint") => ide_cli::lint_cmd(&args[1..]),
        Some("modularize") => ide_cli::modularize_cmd(&args[1..]),
        Some("inspect") => ide_cli::inspect_cmd(&args[1..]),
        Some("command") => ide_cli::command_cmd(&args[1..]),
        Some("scan") => ide_cli::scan_cmd(&args[1..]),
        Some("bench") => ide_cli::bench_cmd(&args[1..]),
        Some("optimize") => ide_cli::optimize_cmd(&args[1..]),
        Some("toolchain") => xclang::toolchain_cmd(&args[1..]),
        Some("profiles") => profile::list(&args[1..]),
        Some("regenerate") if args.len() == 2 => {
            let build = absolute(&args[1]);
            generate(&State::load(&build)?, &build, false, false)?;
            Ok(0)
        }
        Some("exec") => runner::exec(&args[1..]),
        Some("copy") if args.len() == 3 => {
            let text = std::fs::read(&args[1]).map_err(|e| format!("can't read {}: {e}", args[1]))?;
            std::fs::write(&args[2], text).map_err(|e| format!("can't write {}: {e}", args[2]))?;
            Ok(0)
        }
        Some("agent") => {
            print_agent_guide();
            Ok(0)
        }
        Some("--version" | "-V") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("--help" | "-h" | "help") | None => {
            if is_agent_mode() {
                print_agent_guide();
            } else {
                print!("{USAGE}");
            }
            Ok(0)
        }
        Some(c) => Err(format!("unknown command `{c}`, and there is no project here to build\n\n{USAGE}")),
    }
}

/// How a build folder was set up.
#[derive(Default, PartialEq)]
pub struct State {
    pub src: String,
    pub options: BTreeMap<String, String>,
    pub native: Vec<String>,
    pub cross: Vec<String>,
    pub profile: Option<String>,
    /// What the profile was made of. It is something else once the project has a file of that name.
    pub layers: Vec<String>,
}

impl State {
    fn path(build: &str) -> String {
        format!("{build}/kaon-private/setup.json")
    }

    pub fn load(build: &str) -> Result<State, String> {
        let Ok(text) = read(&Self::path(build)) else {
            if let Some(src) = meson_compat::load_meson_source_dir(build)
                .or_else(|| cmake_compat::load_cmake_source_dir(build))
            {
                return Ok(State { src, ..State::default() });
            }
            return Err(format!("{build} isn't a build folder of Kaon, Meson, or CMake"));
        };
        let j: Json = json::from_str(&text).map_err(|e| format!("{}: {e}", Self::path(build)))?;
        let list = |k: &str| -> Vec<String> {
            j[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
        };
        Ok(State {
            src: j["source"].as_str().unwrap_or_default().to_string(),
            options: j["options"]
                .as_object()
                .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
                .unwrap_or_default(),
            native: list("native_files"),
            cross: list("cross_files"),
            profile: j["profile"].as_str().filter(|p| !p.is_empty()).map(String::from),
            layers: list("profile_layers"),
        })
    }

    fn save(&self, build: &str) -> Result<(), String> {
        let j = json!({
            "source": self.src, "options": self.options, "native_files": self.native, "cross_files": self.cross,
            "profile": self.profile.clone().unwrap_or_default(),
            "profile_layers": profile::layer_names(&self.src, self.profile.as_ref()),
        });
        write_if_changed(&Self::path(build), &format!("{j:#}\n")).map(drop)
    }
}

/// The value of an option such as `--native-file x` or `--native-file=x`.
pub fn value_of(args: &[String], i: &mut usize, name: &str) -> Result<Option<String>, String> {
    let a = &args[*i];
    if a == name {
        *i += 1;
        return args.get(*i).cloned().map(Some).ok_or_else(|| format!("{name} needs a value"));
    }
    Ok(a.strip_prefix(name).and_then(|r| r.strip_prefix('=')).map(String::from))
}

/// Adds options to those that a build folder has.
fn change_options(state: &mut State, new: BTreeMap<String, String>) {
    for k in options::replaced_by(new.get("buildtype")) {
        state.options.remove(*k);
    }
    state.options.extend(new);
}

fn define(state: &mut State, text: &str) -> Result<(), String> {
    let (k, v) = text.split_once('=').ok_or_else(|| format!("-D{text} has no value"))?;
    state.options.insert(k.to_string(), v.to_string());
    Ok(())
}

fn setup(args: &[String]) -> Result<u8, String> {
    let mut new = State::default();
    let mut undefines: Vec<String> = Vec::new();
    let mut folders = Vec::new();
    let (mut wipe, mut clear) = (false, false);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = value_of(args, &mut i, "--native-file")? {
            new.native.push(absolute(&v));
        } else if let Some(v) = value_of(args, &mut i, "--cross-file")? {
            new.cross.push(absolute(&v));
        } else if let Some(v) = value_of(args, &mut i, "--buildtype")? {
            new.options.insert("buildtype".into(), v);
        } else if let Some(v) = value_of(args, &mut i, "--profile")? {
            new.profile = Some(v);
        } else if a == "-C" {
            i += 1;
            let cf = args.get(i).ok_or("-C needs a CMake cache file")?;
            let entry = new.options.entry("CMAKE_INITIAL_CACHE".into()).or_default();
            if !entry.is_empty() {
                entry.push(';');
            }
            entry.push_str(cf);
        } else if a == "-U" {
            i += 1;
            undefines.push(args.get(i).ok_or("-U needs a variable name")?.clone());
        } else if let Some(u) = a.strip_prefix("-U") {
            undefines.push(u.to_string());
        } else if a == "-D" {
            i += 1;
            define(&mut new, args.get(i).ok_or("-D needs an option")?)?;
        } else if let Some(d) = a.strip_prefix("-D") {
            define(&mut new, d)?;
        } else if a == "--wipe" {
            (wipe, clear) = (true, true);
        } else if a == "--clearcache" {
            clear = true;
        } else if a == "--reconfigure" {
            // This is what a second `setup` does anyway.
        } else if a.starts_with('-') {
            return Err(format!("unknown option {a}\n\n{USAGE}"));
        } else {
            folders.push(absolute(a));
        }
        i += 1;
    }
    let here = absolute(".");
    let (a, b) = match folders.as_slice() {
        [] => return Err("setup needs a build folder".into()),
        [a] => (a.clone(), here),
        [a, b] => (a.clone(), b.clone()),
        _ => return Err("setup takes at most two folders".into()),
    };
    // They may be given in either order: the source folder is the one with a build file.
    let has = |d: &str| build_file(d).is_some();
    let (build, src) = if !has(&b) && has(&a) { (b, a) } else { (a, b) };
    let old = State::load(&build).ok();
    let src = match &old {
        Some(o) if !has(&src) => o.src.clone(),
        _ if has(&src) => src,
        _ => return Err(format!("{src} has no kaon.build, meson.build, or CMakeLists.txt")),
    };
    if build == src {
        return Err("the build folder can't be the source folder".into());
    }
    let mut state = match old {
        Some(o) if !wipe => o,
        _ => State::default(),
    };
    state.src = src;
    for u in &undefines {
        state.options.retain(|k, _| cmake_compat::strip_cmake_type(k).0 != u.as_str());
        new.options.retain(|k, _| cmake_compat::strip_cmake_type(k).0 != u.as_str());
    }
    change_options(&mut state, new.options);
    if new.profile.is_some() {
        state.profile = new.profile;
    }
    if !new.native.is_empty() {
        state.native = new.native;
    }
    if !new.cross.is_empty() {
        state.cross = new.cross;
    }
    generate(&state, &build, clear, true)?;
    Ok(0)
}

fn configure(args: &[String]) -> Result<u8, String> {
    let mut changes = State::default();
    let mut undefines: Vec<String> = Vec::new();
    let mut build = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-C" {
            i += 1;
            let cf = args.get(i).ok_or("-C needs a CMake cache file")?;
            let entry = changes.options.entry("CMAKE_INITIAL_CACHE".into()).or_default();
            if !entry.is_empty() {
                entry.push(';');
            }
            entry.push_str(cf);
        } else if a == "-U" {
            i += 1;
            undefines.push(args.get(i).ok_or("-U needs a variable name")?.clone());
        } else if let Some(u) = a.strip_prefix("-U") {
            undefines.push(u.to_string());
        } else if a == "-D" {
            i += 1;
            define(&mut changes, args.get(i).ok_or("-D needs an option")?)?;
        } else if let Some(d) = a.strip_prefix("-D") {
            define(&mut changes, d)?;
        } else if a.starts_with('-') {
            return Err(format!("unknown option {a}\n\n{USAGE}"));
        } else {
            build = Some(absolute(a));
        }
        i += 1;
    }
    let build = build.unwrap_or_else(|| absolute("."));
    let has_kaon_setup = is_file(&State::path(&build));
    let is_pure_meson = !has_kaon_setup && meson_compat::is_meson_build_dir(&build);
    let is_pure_cmake = !has_kaon_setup && !is_pure_meson && cmake_compat::is_cmake_build_dir(&build);
    let mut state = State::load(&build)?;
    if changes.options.is_empty() && undefines.is_empty() {
        let j: Json = if is_pure_meson {
            meson_compat::load_meson_options(&build)?
        } else if is_pure_cmake {
            cmake_compat::load_cmake_options(&build)?
        } else {
            let text = read(&format!("{build}/kaon-private/options.json"))?;
            json::from_str(&text)?
        };
        for (title, project) in [("Project options", true), ("Built-in options", false)] {
            println!("{}", paint(title, 1));
            for o in j.as_array().into_iter().flatten().filter(|o| o["project"] == project) {
                let s = |k: &str| o[k].as_str().unwrap_or_default().to_string();
                println!("  {:<32} {:<24} {}", s("name"), s("value"), s("description"));
            }
            println!();
        }
        return Ok(0);
    }
    if is_pure_meson {
        meson_compat::reconfigure_meson_build(&build, &changes.options)?;
        return Ok(0);
    }
    if is_pure_cmake {
        cmake_compat::reconfigure_cmake_build(&build, &changes.options, &undefines)?;
        return Ok(0);
    }
    for u in &undefines {
        state.options.retain(|k, _| cmake_compat::strip_cmake_type(k).0 != u.as_str());
        changes.options.retain(|k, _| cmake_compat::strip_cmake_type(k).0 != u.as_str());
    }
    change_options(&mut state, changes.options);
    generate(&state, &build, false, true)?;
    Ok(0)
}

fn compile(args: &[String]) -> Result<u8, String> {
    let mut build = absolute(".");
    let mut pass = Vec::new();
    let mut args = args.to_vec();
    let save = versions::take(&mut args, "--save")?;
    let mut retrain = false;
    let mut no_daemon = false;
    args.retain(|a| {
        if a == "--retrain" {
            retrain = true;
            false
        } else if a == "--no-daemon" {
            no_daemon = true;
            false
        } else {
            true
        }
    });
    let args = &args;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if args[i] == "--clean" {
            pass.extend(["-t".to_string(), "clean".into()]);
        } else {
            pass.push(args[i].clone());
        }
        i += 1;
    }
    if !pass.iter().any(|a| a == "-t" || a == "--dry-run" || a == "clean") {
        pgo::before_compile(&build, retrain)?;
    }
    let run_build = || -> Result<u8, String> {
        if !no_daemon
            && !retrain
            && let Some(res) = daemon::try_compile_with_daemon(&build, &pass)
        {
            return res;
        }
        runner::shuriken(&build, &pass)
    };
    let Some(save) = save else { return run_build() };
    let how = exec::parse_exec_args(&pass)?;
    if how.subtool.is_some() || how.dry_run {
        return Err("--save is only for building".into());
    }
    let to = versions::save_folder(&State::load(&build)?.src, &save);
    let code = run_build()?;
    if code == 0 {
        versions::save(&build, &to, &how.targets)?;
    }
    Ok(code)
}

/// Reads the project and writes the build files.
fn generate(state: &State, build: &str, clear: bool, by_hand: bool) -> Result<(), String> {
    let start = std::time::Instant::now();
    let layers = state.profile.as_ref().map(|p| profile::layers(&state.src, p)).transpose()?.unwrap_or_default();
    let private = format!("{build}/kaon-private");
    mkdir(&private)?;
    let cache = Rc::new(Cache::load(&private));
    if clear {
        cache.clear();
    }
    let build_machine = Machine::build();
    let mut i = Interp {
        opts: options::Options::new(),
        src: state.src.clone(),
        build: build.to_string(),
        to_src: relative(&state.src, build).unwrap_or(state.src.clone()),
        private: private.clone(),
        subdir: String::new(),
        subproject: String::new(),
        project_dir: String::new(),
        vars: HashMap::new(),
        compilers: BTreeMap::new(),
        native_compilers: BTreeMap::new(),
        native_binaries: HashMap::new(),
        rust: None,
        machine: Rc::new(build_machine.clone()),
        build_machine: Rc::new(build_machine),
        cross: !state.cross.is_empty(),
        binaries: HashMap::new(),
        properties: HashMap::new(),
        cache: cache.clone(),
        project_name: String::new(),
        project_version: String::new(),
        project_license: vec![],
        project_args: HashMap::new(),
        project_link_args: HashMap::new(),
        project_deps: HashMap::new(),
        global_args: HashMap::new(),
        global_link_args: HashMap::new(),
        targets: vec![],
        tests: vec![],
        test_setups: vec![],
        post: vec![],
        regen: vec![],
        summary: vec![],
        subproject_dir: "subprojects".into(),
        subprojects: HashMap::new(),
        dep_overrides: HashMap::new(),
        dep_cache: HashMap::new(),
        program_overrides: HashMap::new(),
        program_cache: HashMap::new(),
        files_read: vec![],
        warned_install: false,
        verbose: std::env::var("KAON_DEBUG").is_ok(),
    };
    if !is_agent_mode() {
        println!("{}", paint(&format!("Kaon {}", env!("CARGO_PKG_VERSION")), 1));
        println!("Source folder: {}\nBuild folder: {build}", i.src);
        if let Some(p) = &state.profile {
            println!("Profile: {p}");
        }
    }
    // Options of variables such as CFLAGS come first, then machine files, then the profile, then the command line.
    if !i.cross {
        for (var, opts) in [
            ("CPPFLAGS", &["c_args", "cpp_args", "objc_args", "objcpp_args"][..]),
            ("CFLAGS", &["c_args"]),
            ("CXXFLAGS", &["cpp_args"]),
            ("OBJCFLAGS", &["objc_args"]),
            ("OBJCXXFLAGS", &["objcpp_args"]),
            ("RUSTFLAGS", &["rust_args"]),
            ("LDFLAGS",&["c_link_args", "cpp_link_args", "objc_link_args", "objcpp_link_args"]),
        ] {
            let Ok(v) = std::env::var(var) else { continue };
            let words: Vec<String> = v.split_whitespace().map(str::to_string).collect();
            if words.is_empty() {
                continue;
            }
            for o in opts {
                let mut items = i
                    .opts
                    .given
                    .get(*o)
                    .and_then(|existing| i.opts.all.get(*o).and_then(|opt| opt.parse(o, existing).ok()))
                    .and_then(|val| match val {
                        options::OptValue::Array(a) => Some(a),
                        _ => None,
                    })
                    .unwrap_or_default();
                items.extend(words.iter().cloned());
                i.opts.given.insert(o.to_string(), options::encode_array_opt(&items));
            }
        }
    }
    let given = i.opts.given.clone();
    for f in &state.native {
        machine_file::load(&mut i, f, false)?;
    }
    if !state.cross.is_empty() {
        // Only the programs are of use then.
        i.native_binaries = std::mem::take(&mut i.binaries);
        i.properties.clear();
        i.opts.given = given;
        for f in &state.cross {
            machine_file::load(&mut i, f, false)?;
        }
    }
    let (native, for_native) = (i.binaries.clone(), i.opts.given.clone());
    for l in &layers {
        l.apply(&mut i)?;
    }
    i.opts.give(state.options.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    let target = i.opts.given.get("b_target").cloned().unwrap_or_default();
    if !target.is_empty() {
        if !state.cross.is_empty() {
            return Err("b_target takes the place of a cross file: use only one of them".into());
        }
        // The arguments of native files and of variables such as CFLAGS are for this machine.
        let keep = |k: &String| k == "b_target" || state.options.contains_key(k);
        i.opts.given.retain(|k, v| keep(k) || for_native.get(k) != Some(v));
        xclang::apply_target(&mut i, &target, native)?;
    }

    let root_bf = build_file(&i.src);
    let is_cmake = root_bf == Some("CMakeLists.txt");
    let is_meson = root_bf == Some("meson.build");
    if is_cmake {
        let outcome = cmake_front::run_native(&mut i);
        cache.save();
        match outcome? {
            cmake_front::CmakeOutcome::NativeOk => {}
            cmake_front::CmakeOutcome::NeedsBridge(reason) => {
                return cmake_front::run_bridge(state, build, &i, &reason);
            }
        }
    } else {
        let result = i.run_file();
        cache.save();
        if let Err(e) = result {
            let formatted = match e.at {
                Some((file, 0)) => format!("{file}: {}", e.msg),
                Some((file, line)) => format!("{file}:{line}: {}", e.msg),
                None => e.msg,
            };
            if is_meson && meson_compat::should_try_bridge(&formatted) && which("meson").is_some() {
                return meson_compat::run_bridge(state, build, &i, &formatted);
            }
            return Err(formatted);
        }
    }
    if i.project_name.is_empty() {
        return Err(format!("{} doesn't call project()", build_file(&i.src).unwrap_or("kaon.build")));
    }
    if i.opts.text("b_target") != target {
        return Err("a project can't set b_target for itself: give it on the command line, in custom.ini or in a profile".into());
    }
    if !is_cmake {
        for n in state.options.keys() {
            if !i.opts.all.contains_key(n) {
                return Err(format!("unknown option `{n}`"));
            }
        }
    }

    let read = start.elapsed();
    let kaon = std::env::current_exe().map_err(|e| e.to_string())?;
    backend::write(&i, &slashes(&kaon.to_string_lossy())).map_err(|e| e.msg)?;
    cache.save();
    if i.verbose && !is_agent_mode() {
        let waited = WAITED.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.0;
        let (read, write) = (read.as_secs_f64() * 1000.0, (start.elapsed() - read).as_secs_f64() * 1000.0);
        println!("Reading {read:.1} ms, of which {waited:.1} ms for other programs. Writing {write:.1} ms");
    }
    let options: Vec<Json> = i
        .opts
        .all
        .iter()
        .map(|(n, o)| {
            json!({"name": n, "value": o.value.to_text(), "description": o.description, "project": o.project})
        })
        .collect();
    write_if_changed(&format!("{private}/options.json"), &format!("{:#}\n", Json::Array(options)))?;
    write_if_changed(&format!("{build}/.gitignore"), "# Written by Kaon.\n*\n")?;
    state.save(build)?;
    for p in &i.post {
        let o = run(&p.cmd, build, &i.script_env(), None)?;
        if is_agent_mode() {
            if o.code != 0 {
                let diag = tail_compact(&format!("{}{}", o.out, o.err), 2048);
                if !diag.is_empty() {
                    eprintln!("{diag}");
                }
            }
        } else {
            print!("{}{}", o.out, o.err);
        }
        if o.code != 0 {
            return Err(format!("the script {} failed with exit code {}", p.cmd.join(" "), o.code));
        }
    }
    // Refresh binary `.kaon_graph` snapshot immediately for zero-parse next build.
    let _ = std::fs::remove_file(format!("{build}/.kaon_graph"));
    let _ = exec::load_graph(build);
    if by_hand && is_file(&format!("{build}/.kaon_log")) {
        runner::shuriken_quiet(build, &["-t", "restat", "build.shuriken"]);
        runner::shuriken_quiet(build, &["-t", "cleandead"]);
    }

    let count = |build: bool| i.targets.iter().filter(|t| matches!(t, value::AnyTarget::Build(_)) == build).count();
    let (hits, runs) = *cache.hits.borrow();
    if is_agent_mode() {
        println!(
            "{}",
            json!({
                "kaon": "configure",
                "build": build,
                "targets": count(true) as i64,
                "custom_targets": count(false) as i64,
                "tests": i.tests.len() as i64,
                "cache_hits": hits as i64,
                "checks": (hits + runs) as i64,
                "elapsed_s": (start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            })
        );
    } else {
        for (section, rows) in &i.summary {
            println!("\n  {}", paint(section, 1));
            let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
            for (k, v) in rows {
                println!("    {k:<width$}: {}", v.replace('\n', &format!("\n{}", " ".repeat(width + 6))));
            }
        }
        println!(
            "\n{} targets, {} custom targets, {} tests. {hits} of {} checks from the cache. Done in {:.1} s.",
            count(true),
            count(false),
            i.tests.len(),
            hits + runs,
            start.elapsed().as_secs_f32()
        );
    }
    Ok(())
}

#[cfg(test)]
mod agent_tests {
    use super::*;

    #[test]
    fn strip_agent_flag_preserves_args_after_double_dash() {
        let raw: Vec<String> = ["compile", "--agent", "-j", "8", "--", "--agent"]
            .into_iter()
            .map(String::from)
            .collect();
        let (clean, found, src) = strip_agent_flag_with(raw, |_| None);
        assert!(found);
        assert_eq!(src, Some("flag"));
        assert_eq!(clean, vec!["compile", "-j", "8", "--", "--agent"]);
    }

    #[test]
    fn auto_detect_agent_env_and_human_override_precedence() {
        // Auto-detects known agent harnesses without explicit --agent flag.
        let (args, on, src) = strip_agent_flag_with(vec!["optimize".into()], |k| {
            (k == "CLAUDECODE").then(|| "1".into())
        });
        assert!(on);
        assert_eq!(src, Some("claude-code"));
        assert_eq!(args, vec!["optimize"]);

        // --human / --no-agent overrides auto-detected agent env.
        let (args, on, _) = strip_agent_flag_with(vec!["--human".into(), "compile".into()], |k| {
            (k == "GEMINI_WORKSPACE_DIR").then(|| "/tmp/ws".into())
        });
        assert!(!on);
        assert_eq!(args, vec!["compile"]);

        // KAON_AGENT=0 overrides auto-detected agent env.
        let (_, on, _) = strip_agent_flag_with(vec!["compile".into()], |k| match k {
            "KAON_AGENT" => Some("0".into()),
            "CODEX_SANDBOX" => Some("1".into()),
            _ => None,
        });
        assert!(!on);

        // `kaon agent optimize --apply` enables agent mode and forwards subcommand.
        let (args, on, _) = strip_agent_flag_with(
            vec!["agent".into(), "optimize".into(), "--apply".into()],
            |_| None,
        );
        assert!(on);
        assert_eq!(args, vec!["optimize", "--apply"]);

        // Bare `kaon agent` keeps subcommand to print JSON capability guide.
        let (args, on, _) = strip_agent_flag_with(vec!["agent".into()], |_| None);
        assert!(on);
        assert_eq!(args, vec!["agent"]);
    }

    #[test]
    fn strip_ansi_and_tail_compact_remove_csi_osc_and_truncate_safely() {
        let noisy = "\x1b[?2026h\x1b]9;4;1;50\x07\x1b[31merror:\x1b[0m λ failed\x1b[?2026l";
        assert_eq!(strip_ansi(noisy), "error: λ failed");
        let long = format!("{}{}", "a".repeat(50), "λ".repeat(20));
        let compact = tail_compact(&long, 25);
        assert!(compact.starts_with("...[truncated "));
        assert!(compact.ends_with("λ"));
    }
}
