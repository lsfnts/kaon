//! Beyond-SOTA Hybrid CMake Frontend for Kaon.
//!
//! Tier 1 (Native Fast-Path): Zero-dependency CMakeLists.txt lexer, AST block parser,
//! variable/condition/generator-expression evaluator, command interpreter, and transitive
//! target-property resolver that lowers directly into Kaon's native `Interp` IR — unlocking
//! `build.shuriken`, KGRF v3 binary graph snapshots, internal Lithify C/C++ caching, KCAS v3
//! content-addressed action caching, `compile_commands.json`, `kaon test`, `kaon watch`, and
//! Kaon's LSP without ever spawning `cmake`.
//!
//! Tier 2 (Zero-Overhead CMake Bridge): When a project uses heavy CMake-specific machinery
//! (such as `add_custom_command`, `FetchContent`, `ExternalProject`, `try_compile`, or a
//! `REQUIRED` CMake-only package), Kaon transparently bridges to `cmake -G Ninja` with
//! content-hash skip caching and immediately pre-warms `.kaon_graph` (KGRF v3) so Kaon's
//! internal Shuriken executes the resulting Ninja graph at full speed.

use crate::interp::Interp;
use crate::toolchain::{LANGS, lang_of};
use crate::util::*;
use crate::value::{AnyTarget, File, IncludeDirs, Kind, Target, Test, Value};
use crate::{State, exec, is_agent_mode, paint};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

/// Result of attempting native `CMakeLists.txt` evaluation.
pub enum CmakeOutcome {
    /// Successfully lowered directly into Kaon's `Interp` IR.
    NativeOk,
    /// Project requires the `cmake -G Ninja` bridge for the stated reason.
    NeedsBridge(String),
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Arg {
    text: String,
    quoted: bool,
    bracket: bool,
}

#[derive(Clone, Debug)]
struct RawCmd {
    name: String,
    args: Vec<Arg>,
    line: u32,
}

fn lex_cmake(src: &str) -> Result<Vec<RawCmd>, String> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut line: u32 = 1;
    let mut out = Vec::new();

    while i < n {
        // Skip whitespace and comments
        match bytes[i] {
            b' ' | b'\t' | b'\r' => {
                i += 1;
                continue;
            }
            b'\n' => {
                line += 1;
                i += 1;
                continue;
            }
            b'#' => {
                // Check for bracket comment #[[...]] or #[=[...]=]
                if i + 1 < n && bytes[i + 1] == b'[' {
                    if let Some((_, next_i, nl)) = try_lex_bracket(bytes, i + 1) {
                        line += nl;
                        i = next_i;
                        continue;
                    }
                }
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }

        // Parse command identifier
        let cmd_line = line;
        let start = i;
        while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i == start {
            return Err(format!("CMake syntax error at line {line}: unexpected `{}`", bytes[i] as char));
        }
        let name = src[start..i].to_ascii_lowercase();

        // Optional horizontal whitespace before '('
        while i < n && matches!(bytes[i], b' ' | b'\t' | b'\r') {
            i += 1;
        }
        if i >= n || bytes[i] != b'(' {
            return Err(format!("CMake syntax error at line {cmd_line}: expected `(` after `{name}`"));
        }
        i += 1; // consume '('

        let mut args = Vec::new();
        let mut depth: i32 = 0;

        loop {
            if i >= n {
                return Err(format!("CMake syntax error at line {cmd_line}: unclosed `(` in `{name}`"));
            }
            match bytes[i] {
                b' ' | b'\t' | b'\r' => {
                    i += 1;
                }
                b'\n' => {
                    line += 1;
                    i += 1;
                }
                b'#' => {
                    if i + 1 < n && bytes[i + 1] == b'[' {
                        if let Some((_, next_i, nl)) = try_lex_bracket(bytes, i + 1) {
                            line += nl;
                            i = next_i;
                            continue;
                        }
                    }
                    while i < n && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'(' => {
                    depth += 1;
                    args.push(Arg { text: "(".into(), quoted: false, bracket: false });
                    i += 1;
                }
                b')' => {
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                    depth -= 1;
                    args.push(Arg { text: ")".into(), quoted: false, bracket: false });
                    i += 1;
                }
                b'"' => {
                    let (text, next_i, nl) = lex_quoted(src, i, line)?;
                    line += nl;
                    i = next_i;
                    args.push(Arg { text, quoted: true, bracket: false });
                }
                b'[' => {
                    if let Some((text, next_i, nl)) = try_lex_bracket(bytes, i) {
                        line += nl;
                        i = next_i;
                        args.push(Arg { text, quoted: false, bracket: true });
                    } else {
                        let (text, next_i) = lex_unquoted(src, i);
                        i = next_i;
                        args.push(Arg { text, quoted: false, bracket: false });
                    }
                }
                _ => {
                    let (text, next_i) = lex_unquoted(src, i);
                    i = next_i;
                    args.push(Arg { text, quoted: false, bracket: false });
                }
            }
        }

        out.push(RawCmd { name, args, line: cmd_line });
    }

    Ok(out)
}

fn try_lex_bracket(bytes: &[u8], start: usize) -> Option<(String, usize, u32)> {
    let n = bytes.len();
    if start >= n || bytes[start] != b'[' {
        return None;
    }
    let mut i = start + 1;
    let mut eq = 0usize;
    while i < n && bytes[i] == b'=' {
        eq += 1;
        i += 1;
    }
    if i >= n || bytes[i] != b'[' {
        return None;
    }
    i += 1; // past opening [=*[
    let mut nl = 0u32;
    if i < n && bytes[i] == b'\r' && i + 1 < n && bytes[i + 1] == b'\n' {
        i += 2;
        nl += 1;
    } else if i < n && bytes[i] == b'\n' {
        i += 1;
        nl += 1;
    }
    let content_start = i;
    while i < n {
        if bytes[i] == b'\n' {
            nl += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b']' {
            let mut j = i + 1;
            let mut close_eq = 0usize;
            while j < n && bytes[j] == b'=' && close_eq < eq {
                close_eq += 1;
                j += 1;
            }
            if close_eq == eq && j < n && bytes[j] == b']' {
                let text = String::from_utf8_lossy(&bytes[content_start..i]).into_owned();
                return Some((text, j + 1, nl));
            }
        }
        i += 1;
    }
    None
}

fn lex_quoted(src: &str, start: usize, start_line: u32) -> Result<(String, usize, u32), String> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = start + 1; // skip opening '"'
    let mut out = String::new();
    let mut nl = 0u32;
    while i < n {
        let b = bytes[i];
        if b == b'"' {
            return Ok((out, i + 1, nl));
        }
        if b == b'\\' && i + 1 < n {
            match bytes[i + 1] {
                b'\n' => {
                    nl += 1;
                    i += 2;
                    continue;
                }
                b'\r' if i + 2 < n && bytes[i + 2] == b'\n' => {
                    nl += 1;
                    i += 3;
                    continue;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                    continue;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                b';' => {
                    out.push(';');
                    i += 2;
                    continue;
                }
                c => {
                    out.push(c as char);
                    i += 2;
                    continue;
                }
            }
        }
        if b == b'\n' {
            nl += 1;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Err(format!("CMake syntax error at line {start_line}: unclosed quoted string"))
}

fn lex_unquoted(src: &str, start: usize) -> (String, usize) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = start;
    let mut out = String::new();
    while i < n {
        let b = bytes[i];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'(' | b')' | b'#') {
            break;
        }
        if b == b'\\' && i + 1 < n {
            match bytes[i + 1] {
                b't' => out.push('\t'),
                b'r' => out.push('\r'),
                b'n' => out.push('\n'),
                c => out.push(c as char),
            }
            i += 2;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, i)
}

// ---------------------------------------------------------------------------
// AST & Block Parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Node {
    Cmd(RawCmd),
    If {
        branches: Vec<(Vec<Arg>, Vec<Node>)>,
        else_body: Vec<Node>,
        line: u32,
    },
    Foreach {
        header: Vec<Arg>,
        body: Vec<Node>,
        line: u32,
    },
    While {
        cond: Vec<Arg>,
        body: Vec<Node>,
        line: u32,
    },
    FuncDef {
        is_macro: bool,
        name: String,
        params: Vec<String>,
        body: Vec<Node>,
    },
    Block {
        body: Vec<Node>,
    },
}

fn parse_blocks(cmds: &[RawCmd]) -> Result<Vec<Node>, String> {
    let mut pos = 0usize;
    parse_until(cmds, &mut pos, &[])
}

fn parse_until(cmds: &[RawCmd], pos: &mut usize, stops: &[&str]) -> Result<Vec<Node>, String> {
    let mut nodes = Vec::new();
    while *pos < cmds.len() {
        let cmd = &cmds[*pos];
        if stops.contains(&cmd.name.as_str()) {
            return Ok(nodes);
        }
        match cmd.name.as_str() {
            "if" => {
                let line = cmd.line;
                let mut branches = Vec::new();
                let mut cond = cmd.args.clone();
                *pos += 1;
                let mut else_body = Vec::new();
                loop {
                    let body = parse_until(cmds, pos, &["elseif", "else", "endif"])?;
                    branches.push((cond, body));
                    if *pos >= cmds.len() {
                        return Err(format!("CMake syntax error at line {line}: missing `endif()`"));
                    }
                    match cmds[*pos].name.as_str() {
                        "elseif" => {
                            cond = cmds[*pos].args.clone();
                            *pos += 1;
                        }
                        "else" => {
                            *pos += 1;
                            else_body = parse_until(cmds, pos, &["endif"])?;
                            if *pos >= cmds.len() || cmds[*pos].name != "endif" {
                                return Err(format!("CMake syntax error at line {line}: missing `endif()`"));
                            }
                            *pos += 1;
                            break;
                        }
                        "endif" => {
                            *pos += 1;
                            break;
                        }
                        _ => unreachable!(),
                    }
                }
                nodes.push(Node::If { branches, else_body, line });
            }
            "foreach" => {
                let line = cmd.line;
                let header = cmd.args.clone();
                *pos += 1;
                let body = parse_until(cmds, pos, &["endforeach"])?;
                if *pos >= cmds.len() || cmds[*pos].name != "endforeach" {
                    return Err(format!("CMake syntax error at line {line}: missing `endforeach()`"));
                }
                *pos += 1;
                nodes.push(Node::Foreach { header, body, line });
            }
            "while" => {
                let line = cmd.line;
                let cond = cmd.args.clone();
                *pos += 1;
                let body = parse_until(cmds, pos, &["endwhile"])?;
                if *pos >= cmds.len() || cmds[*pos].name != "endwhile" {
                    return Err(format!("CMake syntax error at line {line}: missing `endwhile()`"));
                }
                *pos += 1;
                nodes.push(Node::While { cond, body, line });
            }
            "function" | "macro" => {
                let is_macro = cmd.name == "macro";
                let line = cmd.line;
                let end_kw = if is_macro { "endmacro" } else { "endfunction" };
                let fn_name = cmd.args.first().map(|a| a.text.to_ascii_lowercase()).unwrap_or_default();
                let params: Vec<String> = cmd.args.iter().skip(1).map(|a| a.text.clone()).collect();
                *pos += 1;
                let body = parse_until(cmds, pos, &[end_kw])?;
                if *pos >= cmds.len() || cmds[*pos].name != end_kw {
                    return Err(format!("CMake syntax error at line {line}: missing `{end_kw}()`"));
                }
                *pos += 1;
                nodes.push(Node::FuncDef { is_macro, name: fn_name, params, body });
            }
            "block" => {
                let line = cmd.line;
                *pos += 1;
                let body = parse_until(cmds, pos, &["endblock"])?;
                if *pos >= cmds.len() || cmds[*pos].name != "endblock" {
                    return Err(format!("CMake syntax error at line {line}: missing `endblock()`"));
                }
                *pos += 1;
                nodes.push(Node::Block { body });
            }
            _ => {
                nodes.push(Node::Cmd(cmd.clone()));
                *pos += 1;
            }
        }
    }
    Ok(nodes)
}

// ---------------------------------------------------------------------------
// CMake IR (Target Model)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmakeKind {
    Executable,
    Static,
    Shared,
    Module,
    Object,
    Interface,
    Alias,
    Imported,
}

#[derive(Clone, Debug, Default)]
struct CmakeTarget {
    name: String,
    kind: Option<CmakeKind>,
    alias_of: Option<String>,
    subdir: String,
    src_dir: String,
    bin_dir: String,
    exclude_from_all: bool,
    // Direct (PRIVATE + PUBLIC)
    sources: Vec<String>,
    include_dirs: Vec<(String, bool)>, // (path, is_system)
    compile_defs: Vec<String>,
    compile_opts: Vec<String>,
    link_libs: Vec<String>,
    link_opts: Vec<String>,
    // Interface (PUBLIC + INTERFACE)
    iface_sources: Vec<String>,
    iface_include_dirs: Vec<(String, bool)>,
    iface_compile_defs: Vec<String>,
    iface_compile_opts: Vec<String>,
    iface_link_libs: Vec<String>,
    iface_link_opts: Vec<String>,
    // Properties
    props: HashMap<String, String>,
}

#[derive(Clone, Debug)]
struct CmakeTest {
    name: String,
    cmd: Vec<String>,
    workdir: String,
}

#[derive(Clone, Debug, Default)]
struct DirDefaults {
    include_dirs: Vec<(String, bool)>,
    compile_defs: Vec<String>,
    compile_opts: Vec<String>,
    link_libs: Vec<String>,
    link_opts: Vec<String>,
}

#[derive(Clone, Debug)]
struct UserCallable {
    is_macro: bool,
    params: Vec<String>,
    body: Vec<Node>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Next,
    Break,
    Continue,
    Return,
}

enum EvalErr {
    Bridge(String),
    Fatal(String),
}

type Ev<T> = Result<T, EvalErr>;

// ---------------------------------------------------------------------------
// Evaluator State
// ---------------------------------------------------------------------------

struct CmakeEval {
    root_src: String,
    root_bin: String,
    scopes: Vec<HashMap<String, String>>,
    cache: HashMap<String, String>,
    dir_stack: Vec<DirDefaults>,
    callables: HashMap<String, UserCallable>,
    targets: HashMap<String, CmakeTarget>,
    target_order: Vec<String>,
    tests: Vec<CmakeTest>,
    files_read: Vec<String>,
    languages: Vec<String>,
    project_name: String,
    project_version: String,
    build_type: String,
    is_windows: bool,
    is_darwin: bool,
    is_linux: bool,
    c_compiler_id: String,
    cxx_compiler_id: String,
    testing_enabled: bool,
}

impl CmakeEval {
    fn new(i: &Interp) -> Self {
        let root_src = i.src.clone();
        let root_bin = i.build.clone();
        let build_type = match i.opts.text("buildtype").as_str() {
            "debug" => "Debug",
            "debugoptimized" => "RelWithDebInfo",
            "minsize" => "MinSizeRel",
            _ => "Release",
        }
        .to_string();

        let is_windows = i.machine.windows();
        let is_darwin = i.machine.darwin();
        let is_linux = i.machine.system == "linux";

        let mut vars = HashMap::new();
        vars.insert("CMAKE_SOURCE_DIR".into(), root_src.clone());
        vars.insert("CMAKE_BINARY_DIR".into(), root_bin.clone());
        vars.insert("CMAKE_CURRENT_SOURCE_DIR".into(), root_src.clone());
        vars.insert("CMAKE_CURRENT_BINARY_DIR".into(), root_bin.clone());
        vars.insert("CMAKE_CURRENT_LIST_DIR".into(), root_src.clone());
        vars.insert("CMAKE_CURRENT_LIST_FILE".into(), join(&root_src, "CMakeLists.txt"));
        vars.insert("PROJECT_SOURCE_DIR".into(), root_src.clone());
        vars.insert("PROJECT_BINARY_DIR".into(), root_bin.clone());
        vars.insert("CMAKE_BUILD_TYPE".into(), build_type.clone());
        vars.insert("CMAKE_VERSION".into(), "3.30.0".into());
        vars.insert("CMAKE_MAJOR_VERSION".into(), "3".into());
        vars.insert("CMAKE_MINOR_VERSION".into(), "30".into());
        vars.insert("CMAKE_PATCH_VERSION".into(), "0".into());
        vars.insert("CMAKE_GENERATOR".into(), "Ninja".into());
        vars.insert("CMAKE_SYSTEM_PROCESSOR".into(), i.machine.cpu_family.clone());
        vars.insert("CMAKE_HOST_SYSTEM_PROCESSOR".into(), i.build_machine.cpu_family.clone());
        vars.insert("CMAKE_SIZEOF_VOID_P".into(), "8".into());
        vars.insert("CMAKE_C_COMPILER_ID".into(), "Clang".into());
        vars.insert("CMAKE_CXX_COMPILER_ID".into(), "Clang".into());

        if is_windows {
            vars.insert("WIN32".into(), "1".into());
            vars.insert("CMAKE_SYSTEM_NAME".into(), "Windows".into());
            vars.insert("CMAKE_HOST_SYSTEM_NAME".into(), "Windows".into());
            vars.insert("CMAKE_HOST_WIN32".into(), "1".into());
            vars.insert("MINGW".into(), "1".into());
        } else if is_darwin {
            vars.insert("APPLE".into(), "1".into());
            vars.insert("UNIX".into(), "1".into());
            vars.insert("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
            vars.insert("CMAKE_HOST_SYSTEM_NAME".into(), "Darwin".into());
            vars.insert("CMAKE_HOST_APPLE".into(), "1".into());
            vars.insert("CMAKE_HOST_UNIX".into(), "1".into());
        } else {
            vars.insert("UNIX".into(), "1".into());
            vars.insert("LINUX".into(), "1".into());
            vars.insert("CMAKE_SYSTEM_NAME".into(), "Linux".into());
            vars.insert("CMAKE_HOST_SYSTEM_NAME".into(), "Linux".into());
            vars.insert("CMAKE_HOST_UNIX".into(), "1".into());
        }

        // Seed cache from Kaon CLI options (e.g. `BUILD_SHARED_LIBS=ON` or `FOO=bar`)
        let mut cache = HashMap::new();
        for (k, v) in &i.opts.given {
            cache.insert(k.clone(), v.clone());
        }
        if let Some(lib) = i.opts.given.get("default_library") {
            if lib == "shared" {
                cache.insert("BUILD_SHARED_LIBS".into(), "ON".into());
            } else if lib == "static" {
                cache.insert("BUILD_SHARED_LIBS".into(), "OFF".into());
            }
        }

        CmakeEval {
            root_src,
            root_bin,
            scopes: vec![vars],
            cache,
            dir_stack: vec![DirDefaults::default()],
            callables: HashMap::new(),
            targets: HashMap::new(),
            target_order: Vec::new(),
            tests: Vec::new(),
            files_read: Vec::new(),
            languages: Vec::new(),
            project_name: String::new(),
            project_version: String::new(),
            build_type,
            is_windows,
            is_darwin,
            is_linux,
            c_compiler_id: "Clang".into(),
            cxx_compiler_id: "Clang".into(),
            testing_enabled: false,
        }
    }

    fn get_var(&self, name: &str) -> Option<String> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Some(v.clone());
            }
        }
        self.cache.get(name).cloned()
    }

    fn set_var(&mut self, name: &str, val: String) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), val);
        }
    }

    fn set_parent_var(&mut self, name: &str, val: String) {
        let len = self.scopes.len();
        if len >= 2 {
            self.scopes[len - 2].insert(name.to_string(), val);
        } else {
            self.set_var(name, val);
        }
    }

    fn unset_var(&mut self, name: &str, cache: bool) {
        if cache {
            self.cache.remove(name);
        } else if let Some(scope) = self.scopes.last_mut() {
            scope.remove(name);
        }
    }

    fn cur_src_dir(&self) -> String {
        self.get_var("CMAKE_CURRENT_SOURCE_DIR").unwrap_or_else(|| self.root_src.clone())
    }

    fn cur_bin_dir(&self) -> String {
        self.get_var("CMAKE_CURRENT_BINARY_DIR").unwrap_or_else(|| self.root_bin.clone())
    }

    fn cur_subdir(&self) -> String {
        let cur = self.cur_src_dir();
        if cur == self.root_src {
            String::new()
        } else {
            relative(&cur, &self.root_src).unwrap_or_default()
        }
    }

    /// Recursively expands `${VAR}`, `$ENV{VAR}`, and `$CACHE{VAR}`.
    fn expand_str(&self, input: &str) -> String {
        let mut s = input.to_string();
        for _ in 0..16 {
            let Some(next) = self.expand_once(&s) else {
                break;
            };
            s = next;
        }
        s
    }

    fn expand_once(&self, s: &str) -> Option<String> {
        let bytes = s.as_bytes();
        let n = bytes.len();
        let mut i = 0usize;
        let mut changed = false;
        let mut out = String::with_capacity(n);

        while i < n {
            if bytes[i] == b'$' {
                // $ENV{...}
                if s[i..].starts_with("$ENV{") {
                    if let Some(end) = find_matching_brace(s, i + 5) {
                        let inner = &s[i + 5..end];
                        let name = self.expand_str(inner);
                        if let Ok(v) = std::env::var(&name) {
                            out.push_str(&v);
                        }
                        i = end + 1;
                        changed = true;
                        continue;
                    }
                }
                // $CACHE{...}
                if s[i..].starts_with("$CACHE{") {
                    if let Some(end) = find_matching_brace(s, i + 7) {
                        let inner = &s[i + 7..end];
                        let name = self.expand_str(inner);
                        if let Some(v) = self.cache.get(&name) {
                            out.push_str(v);
                        }
                        i = end + 1;
                        changed = true;
                        continue;
                    }
                }
                // ${...}
                if i + 1 < n && bytes[i + 1] == b'{' {
                    if let Some(end) = find_matching_brace(s, i + 2) {
                        let inner = &s[i + 2..end];
                        let name = self.expand_str(inner);
                        if let Some(v) = self.get_var(&name) {
                            out.push_str(&v);
                        }
                        i = end + 1;
                        changed = true;
                        continue;
                    }
                }
            }
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        changed.then_some(out)
    }

    /// Expands raw command arguments into CMake's flattened argument list (splitting
    /// unquoted `;` lists while preserving quoted arguments as single strings).
    fn eval_args(&self, args: &[Arg]) -> Vec<String> {
        let mut out = Vec::new();
        for a in args {
            if a.bracket {
                out.push(a.text.clone());
            } else if a.quoted {
                out.push(self.expand_str(&a.text));
            } else {
                let expanded = self.expand_str(&a.text);
                if expanded.is_empty() {
                    continue;
                }
                if expanded.contains(';') {
                    for item in expanded.split(';') {
                        if !item.is_empty() {
                            out.push(item.to_string());
                        }
                    }
                } else {
                    out.push(expanded);
                }
            }
        }
        out
    }

    /// Evaluates CMake generator expressions `$<...>` to concrete strings.
    fn eval_genex(&self, s: &str, lang_hint: Option<&str>) -> String {
        let mut cur = s.to_string();
        for _ in 0..16 {
            let Some(start) = cur.rfind("$<") else {
                break;
            };
            let Some(rel_end) = cur[start + 2..].find('>') else {
                break;
            };
            let end = start + 2 + rel_end;
            let body = &cur[start + 2..end];
            let replacement = self.eval_genex_atom(body, lang_hint);
            cur.replace_range(start..=end, &replacement);
        }
        cur
    }

    fn eval_genex_atom(&self, body: &str, lang_hint: Option<&str>) -> String {
        match body {
            "ANGLE-R" => return ">".into(),
            "COMMA" => return ",".into(),
            "SEMICOLON" => return ";".into(),
            "CONFIG" => return self.build_type.clone(),
            "PLATFORM_ID" => {
                return if self.is_windows {
                    "Windows"
                } else if self.is_darwin {
                    "Darwin"
                } else {
                    "Linux"
                }
                .into();
            }
            "C_COMPILER_ID" => return self.c_compiler_id.clone(),
            "CXX_COMPILER_ID" => return self.cxx_compiler_id.clone(),
            _ => {}
        }
        let Some((op, arg)) = body.split_once(':') else {
            return String::new();
        };
        match op {
            "BUILD_INTERFACE" | "BUILD_LOCAL_INTERFACE" => arg.to_string(),
            "INSTALL_INTERFACE" | "0" => String::new(),
            "1" => arg.to_string(),
            "BOOL" => if is_truthy(arg) { "1" } else { "0" }.into(),
            "NOT" => if is_truthy(arg) { "0" } else { "1" }.into(),
            "AND" => if arg.split(',').all(is_truthy) { "1" } else { "0" }.into(),
            "OR" => if arg.split(',').any(is_truthy) { "1" } else { "0" }.into(),
            "CONFIG" => {
                let hit = arg.split(',').any(|c| c.eq_ignore_ascii_case(&self.build_type));
                if hit { "1" } else { "0" }.into()
            }
            "STREQUAL" => {
                if let Some((a, b)) = arg.split_once(',') {
                    if a == b { "1" } else { "0" }.into()
                } else {
                    "0".into()
                }
            }
            "PLATFORM_ID" => {
                let plat = if self.is_windows {
                    "Windows"
                } else if self.is_darwin {
                    "Darwin"
                } else {
                    "Linux"
                };
                let hit = arg.split(',').any(|p| p.eq_ignore_ascii_case(plat));
                if hit { "1" } else { "0" }.into()
            }
            "C_COMPILER_ID" => {
                let hit = arg.split(',').any(|id| id.eq_ignore_ascii_case(&self.c_compiler_id));
                if hit { "1" } else { "0" }.into()
            }
            "CXX_COMPILER_ID" => {
                let hit = arg.split(',').any(|id| id.eq_ignore_ascii_case(&self.cxx_compiler_id));
                if hit { "1" } else { "0" }.into()
            }
            "COMPILE_LANGUAGE" => {
                if let Some(lh) = lang_hint {
                    let hit = arg.split(',').any(|l| l.eq_ignore_ascii_case(lh));
                    if hit { "1" } else { "0" }.into()
                } else {
                    // Preserve for language-specific dispatch if possible; default true for C/CXX
                    if arg.split(',').any(|l| matches!(l, "C" | "CXX")) { "1" } else { "0" }.into()
                }
            }
            "IF" => {
                let parts: Vec<&str> = arg.splitn(3, ',').collect();
                if parts.len() == 3 {
                    if is_truthy(parts[0]) { parts[1] } else { parts[2] }.to_string()
                } else {
                    String::new()
                }
            }
            "TARGET_PROPERTY" => {
                if let Some((tgt, prop)) = arg.split_once(',') {
                    self.targets
                        .get(tgt)
                        .and_then(|t| t.props.get(prop))
                        .cloned()
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            }
            "TARGET_OBJECTS" => format!("__KAON_OBJ_TARGET__:{arg}"),
            "TARGET_FILE" => format!("__KAON_TARGET_FILE__:{arg}"),
            _ => {
                // Unknown genex: if it looks like `$<COND:VALUE>` where COND is 0/1
                if op == "0" {
                    String::new()
                } else if op == "1" {
                    arg.to_string()
                } else {
                    String::new()
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Condition Evaluator
    // -----------------------------------------------------------------------

    fn eval_cond(&self, raw_args: &[Arg]) -> bool {
        // Keep quoted flag so `if("FOO")` is not dereferenced as a variable unless needed
        let mut tokens: Vec<(String, bool)> = Vec::new();
        for a in raw_args {
            if a.bracket {
                tokens.push((a.text.clone(), true));
            } else if a.quoted {
                tokens.push((self.expand_str(&a.text), true));
            } else {
                let s = self.expand_str(&a.text);
                if s.is_empty() {
                    continue;
                }
                if s.contains(';') {
                    for part in s.split(';') {
                        tokens.push((part.to_string(), false));
                    }
                } else {
                    tokens.push((s, false));
                }
            }
        }
        let mut pos = 0usize;
        self.cond_or(&tokens, &mut pos)
    }

    fn cond_or(&self, toks: &[(String, bool)], pos: &mut usize) -> bool {
        let mut lhs = self.cond_and(toks, pos);
        while *pos < toks.len() && !toks[*pos].1 && toks[*pos].0 == "OR" {
            *pos += 1;
            let rhs = self.cond_and(toks, pos);
            lhs = lhs || rhs;
        }
        lhs
    }

    fn cond_and(&self, toks: &[(String, bool)], pos: &mut usize) -> bool {
        let mut lhs = self.cond_not(toks, pos);
        while *pos < toks.len() && !toks[*pos].1 && toks[*pos].0 == "AND" {
            *pos += 1;
            let rhs = self.cond_not(toks, pos);
            lhs = lhs && rhs;
        }
        lhs
    }

    fn cond_not(&self, toks: &[(String, bool)], pos: &mut usize) -> bool {
        if *pos < toks.len() && !toks[*pos].1 && toks[*pos].0 == "NOT" {
            *pos += 1;
            return !self.cond_not(toks, pos);
        }
        self.cond_atom(toks, pos)
    }

    fn resolve_cond_val(&self, tok: &(String, bool)) -> String {
        if tok.1 {
            tok.0.clone()
        } else {
            self.get_var(&tok.0).unwrap_or_else(|| tok.0.clone())
        }
    }

    fn cond_atom(&self, toks: &[(String, bool)], pos: &mut usize) -> bool {
        if *pos >= toks.len() {
            return false;
        }
        if !toks[*pos].1 && toks[*pos].0 == "(" {
            *pos += 1;
            let v = self.cond_or(toks, pos);
            if *pos < toks.len() && toks[*pos].0 == ")" {
                *pos += 1;
            }
            return v;
        }

        // Unary operators
        if !toks[*pos].1 && *pos + 1 < toks.len() {
            let op = toks[*pos].0.as_str();
            let arg = &toks[*pos + 1];
            match op {
                "DEFINED" => {
                    *pos += 2;
                    let name = &arg.0;
                    if let Some(env_name) = name.strip_prefix("ENV{").and_then(|s| s.strip_suffix('}')) {
                        return std::env::var_os(env_name).is_some();
                    }
                    if let Some(c_name) = name.strip_prefix("CACHE{").and_then(|s| s.strip_suffix('}')) {
                        return self.cache.contains_key(c_name);
                    }
                    return self.get_var(name).is_some();
                }
                "TARGET" => {
                    *pos += 2;
                    return self.targets.contains_key(&arg.0);
                }
                "COMMAND" => {
                    *pos += 2;
                    let low = arg.0.to_ascii_lowercase();
                    return self.callables.contains_key(&low) || is_builtin_command(&low);
                }
                "EXISTS" => {
                    *pos += 2;
                    let p = self.resolve_path(&arg.0);
                    return is_file(&p) || is_dir(&p);
                }
                "IS_DIRECTORY" => {
                    *pos += 2;
                    return is_dir(&self.resolve_path(&arg.0));
                }
                "IS_ABSOLUTE" => {
                    *pos += 2;
                    return is_abs(&slashes(&arg.0));
                }
                "POLICY" => {
                    *pos += 2;
                    return true;
                }
                _ => {}
            }
        }

        // Binary operators
        if *pos + 2 < toks.len() && !toks[*pos + 1].1 {
            let op = toks[*pos + 1].0.as_str();
            let is_bin = matches!(
                op,
                "STREQUAL"
                    | "STRLESS"
                    | "STRGREATER"
                    | "STRLESS_EQUAL"
                    | "STRGREATER_EQUAL"
                    | "EQUAL"
                    | "LESS"
                    | "GREATER"
                    | "LESS_EQUAL"
                    | "GREATER_EQUAL"
                    | "VERSION_EQUAL"
                    | "VERSION_LESS"
                    | "VERSION_GREATER"
                    | "VERSION_LESS_EQUAL"
                    | "VERSION_GREATER_EQUAL"
                    | "IN_LIST"
                    | "MATCHES"
            );
            if is_bin {
                let lhs_tok = &toks[*pos];
                let rhs_tok = &toks[*pos + 2];
                *pos += 3;
                let lhs = self.resolve_cond_val(lhs_tok);
                let rhs = self.resolve_cond_val(rhs_tok);
                return match op {
                    "STREQUAL" => lhs == rhs,
                    "STRLESS" => lhs < rhs,
                    "STRGREATER" => lhs > rhs,
                    "STRLESS_EQUAL" => lhs <= rhs,
                    "STRGREATER_EQUAL" => lhs >= rhs,
                    "EQUAL" => parse_num(&lhs) == parse_num(&rhs),
                    "LESS" => parse_num(&lhs) < parse_num(&rhs),
                    "GREATER" => parse_num(&lhs) > parse_num(&rhs),
                    "LESS_EQUAL" => parse_num(&lhs) <= parse_num(&rhs),
                    "GREATER_EQUAL" => parse_num(&lhs) >= parse_num(&rhs),
                    "VERSION_EQUAL" => cmp_version(&lhs, &rhs) == std::cmp::Ordering::Equal,
                    "VERSION_LESS" => cmp_version(&lhs, &rhs) == std::cmp::Ordering::Less,
                    "VERSION_GREATER" => cmp_version(&lhs, &rhs) == std::cmp::Ordering::Greater,
                    "VERSION_LESS_EQUAL" => cmp_version(&lhs, &rhs) != std::cmp::Ordering::Greater,
                    "VERSION_GREATER_EQUAL" => cmp_version(&lhs, &rhs) != std::cmp::Ordering::Less,
                    "IN_LIST" => {
                        let list = self.get_var(&rhs_tok.0).unwrap_or(rhs);
                        list.split(';').any(|item| item == lhs)
                    }
                    "MATCHES" => simple_regex_match(&rhs, &lhs),
                    _ => false,
                };
            }
        }

        // Single value truthiness
        let tok = &toks[*pos];
        *pos += 1;
        if tok.1 {
            is_truthy(&tok.0)
        } else if is_cmake_bool_const(&tok.0) {
            is_truthy(&tok.0)
        } else {
            self.get_var(&tok.0).is_some_and(|v| is_truthy(&v))
        }
    }

    fn resolve_path(&self, p: &str) -> String {
        let p = slashes(p);
        if is_abs(&p) {
            normalize(&p)
        } else {
            normalize(&join(&self.cur_src_dir(), &p))
        }
    }

    // -----------------------------------------------------------------------
    // Execution Engine
    // -----------------------------------------------------------------------

    fn run_file(&mut self, path: &str) -> Ev<()> {
        let norm = normalize(&slashes(path));
        let text = read(&norm).map_err(EvalErr::Fatal)?;
        if !self.files_read.contains(&norm) {
            self.files_read.push(norm.clone());
        }
        let cmds = lex_cmake(&text).map_err(EvalErr::Fatal)?;
        let ast = parse_blocks(&cmds).map_err(EvalErr::Fatal)?;
        let prev_file = self.get_var("CMAKE_CURRENT_LIST_FILE");
        let prev_dir = self.get_var("CMAKE_CURRENT_LIST_DIR");
        self.set_var("CMAKE_CURRENT_LIST_FILE", norm.clone());
        self.set_var("CMAKE_CURRENT_LIST_DIR", dirname(&norm).to_string());
        let res = self.exec_nodes(&ast);
        if let Some(f) = prev_file {
            self.set_var("CMAKE_CURRENT_LIST_FILE", f);
        }
        if let Some(d) = prev_dir {
            self.set_var("CMAKE_CURRENT_LIST_DIR", d);
        }
        res.map(|_| ())
    }

    fn exec_nodes(&mut self, nodes: &[Node]) -> Ev<Flow> {
        for node in nodes {
            let flow = self.exec_node(node)?;
            if flow != Flow::Next {
                return Ok(flow);
            }
        }
        Ok(Flow::Next)
    }

    fn exec_node(&mut self, node: &Node) -> Ev<Flow> {
        match node {
            Node::If { branches, else_body, .. } => {
                for (cond, body) in branches {
                    if self.eval_cond(cond) {
                        return self.exec_nodes(body);
                    }
                }
                self.exec_nodes(else_body)
            }
            Node::Foreach { header, body, .. } => self.exec_foreach(header, body),
            Node::While { cond, body, .. } => {
                let mut guard = 0usize;
                while self.eval_cond(cond) {
                    guard += 1;
                    if guard > 10_000 {
                        return Err(EvalErr::Bridge("while() loop exceeded 10,000 iterations".into()));
                    }
                    match self.exec_nodes(body)? {
                        Flow::Break => break,
                        Flow::Return => return Ok(Flow::Return),
                        Flow::Continue | Flow::Next => {}
                    }
                }
                Ok(Flow::Next)
            }
            Node::FuncDef { is_macro, name, params, body } => {
                self.callables.insert(
                    name.clone(),
                    UserCallable { is_macro: *is_macro, params: params.clone(), body: body.clone() },
                );
                Ok(Flow::Next)
            }
            Node::Block { body } => {
                self.scopes.push(HashMap::new());
                let res = self.exec_nodes(body);
                self.scopes.pop();
                res
            }
            Node::Cmd(cmd) => self.exec_cmd(cmd),
        }
    }

    fn exec_foreach(&mut self, header: &[Arg], body: &[Node]) -> Ev<Flow> {
        let args = self.eval_args(header);
        if args.is_empty() {
            return Ok(Flow::Next);
        }
        let var = args[0].clone();
        let items: Vec<String> = if args.len() >= 3 && args[1] == "RANGE" {
            let nums: Vec<i64> = args[2..].iter().filter_map(|s| s.parse().ok()).collect();
            match nums.as_slice() {
                [stop] => (0..=*stop).map(|n| n.to_string()).collect(),
                [start, stop] => (*start..=*stop).map(|n| n.to_string()).collect(),
                [start, stop, step] if *step > 0 => {
                    let mut v = Vec::new();
                    let mut cur = *start;
                    while cur <= *stop {
                        v.push(cur.to_string());
                        cur += *step;
                    }
                    v
                }
                _ => vec![],
            }
        } else if args.len() >= 3 && args[1] == "IN" {
            let mut out = Vec::new();
            let mut mode = "";
            let tail = &args[2..];
            for (idx, a) in tail.iter().enumerate() {
                let is_trailing_var = mode == "LISTS" && idx + 1 == tail.len() && self.get_var(a).is_some();
                match a.as_str() {
                    "LISTS" if !is_trailing_var => mode = "LISTS",
                    "ITEMS" if !is_trailing_var => mode = "ITEMS",
                    _ => {
                        if mode == "LISTS" {
                            if let Some(val) = self.get_var(a) {
                                out.extend(val.split(';').filter(|s| !s.is_empty()).map(String::from));
                            }
                        } else {
                            out.push(a.clone());
                        }
                    }
                }
            }
            out
        } else {
            args[1..].to_vec()
        };

        for item in items {
            self.set_var(&var, item);
            match self.exec_nodes(body)? {
                Flow::Break => break,
                Flow::Return => return Ok(Flow::Return),
                Flow::Continue | Flow::Next => {}
            }
        }
        Ok(Flow::Next)
    }

    fn exec_cmd(&mut self, cmd: &RawCmd) -> Ev<Flow> {
        let name = cmd.name.as_str();
        // User-defined function or macro takes precedence
        if let Some(cb) = self.callables.get(name).cloned() {
            let args = self.eval_args(&cmd.args);
            if cb.is_macro {
                let saved = self.scopes.last().cloned().unwrap_or_default();
                self.bind_call_args(&cb.params, &args);
                let flow = self.exec_nodes(&cb.body)?;
                // Restore only parameter variables; keep variables set inside macro
                for p in &cb.params {
                    if let Some(old) = saved.get(p) {
                        self.set_var(p, old.clone());
                    } else {
                        self.unset_var(p, false);
                    }
                }
                return Ok(flow);
            } else {
                self.scopes.push(HashMap::new());
                self.bind_call_args(&cb.params, &args);
                let flow = self.exec_nodes(&cb.body)?;
                self.scopes.pop();
                return Ok(if flow == Flow::Return { Flow::Next } else { flow });
            }
        }

        let args = self.eval_args(&cmd.args);
        match name {
            "break" => return Ok(Flow::Break),
            "continue" => return Ok(Flow::Continue),
            "return" => return Ok(Flow::Return),

            "cmake_minimum_required" | "cmake_policy" | "mark_as_advanced" | "install" | "export"
            | "source_group" | "set_source_files_properties" | "cmake_parse_arguments" => {
                if name == "cmake_parse_arguments" {
                    self.cmd_parse_arguments(&args);
                }
            }

            "project" => self.cmd_project(&args),
            "enable_language" => {
                for l in &args {
                    if !self.languages.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                        self.languages.push(l.clone());
                    }
                }
            }

            "set" => self.cmd_set(&args),
            "unset" => {
                if let Some(var) = args.first() {
                    let is_cache = args.get(1).is_some_and(|s| s == "CACHE");
                    self.unset_var(var, is_cache);
                }
            }
            "option" => {
                if let Some(var) = args.first() {
                    let default = args.get(2).map(|s| s.as_str()).unwrap_or("OFF");
                    if !self.cache.contains_key(var) && self.get_var(var).is_none() {
                        self.cache.insert(var.clone(), default.to_string());
                    }
                }
            }

            "list" => self.cmd_list(&args)?,
            "string" => self.cmd_string(&args)?,
            "math" => self.cmd_math(&args)?,
            "file" => self.cmd_file(&args)?,
            "configure_file" => self.cmd_configure_file(&args)?,
            "get_filename_component" => self.cmd_get_filename_component(&args),
            "include" => self.cmd_include(&args)?,
            "add_subdirectory" => self.cmd_add_subdirectory(&args)?,

            "add_executable" => self.cmd_add_executable(&args),
            "add_library" => self.cmd_add_library(&args),
            "target_sources" => self.cmd_target_prop_list(&args, TargetList::Sources),
            "target_include_directories" => self.cmd_target_prop_list(&args, TargetList::IncludeDirs),
            "target_compile_definitions" => self.cmd_target_prop_list(&args, TargetList::CompileDefs),
            "target_compile_options" => self.cmd_target_prop_list(&args, TargetList::CompileOpts),
            "target_link_libraries" => self.cmd_target_prop_list(&args, TargetList::LinkLibs),
            "target_link_options" => self.cmd_target_prop_list(&args, TargetList::LinkOpts),
            "target_compile_features" => self.cmd_target_compile_features(&args),

            "include_directories" => {
                let mut system = false;
                for a in &args {
                    match a.as_str() {
                        "SYSTEM" => system = true,
                        "BEFORE" | "AFTER" => {}
                        dir => {
                            let p = self.resolve_path(dir);
                            if let Some(d) = self.dir_stack.last_mut() {
                                d.include_dirs.push((p, system));
                            }
                        }
                    }
                }
            }
            "add_definitions" => {
                if let Some(d) = self.dir_stack.last_mut() {
                    for a in &args {
                        if let Some(def) = a.strip_prefix("-D").or_else(|| a.strip_prefix("/D")) {
                            d.compile_defs.push(def.to_string());
                        } else {
                            d.compile_opts.push(a.clone());
                        }
                    }
                }
            }
            "add_compile_definitions" => {
                if let Some(d) = self.dir_stack.last_mut() {
                    d.compile_defs.extend(args.iter().cloned());
                }
            }
            "add_compile_options" => {
                if let Some(d) = self.dir_stack.last_mut() {
                    d.compile_opts.extend(args.iter().cloned());
                }
            }
            "add_link_options" => {
                if let Some(d) = self.dir_stack.last_mut() {
                    d.link_opts.extend(args.iter().cloned());
                }
            }
            "link_libraries" => {
                if let Some(d) = self.dir_stack.last_mut() {
                    d.link_libs.extend(args.iter().cloned());
                }
            }
            "link_directories" => {
                let opts: Vec<String> = args
                    .iter()
                    .filter(|a| !matches!(a.as_str(), "BEFORE" | "AFTER"))
                    .map(|a| format!("-L{}", self.resolve_path(a)))
                    .collect();
                if let Some(d) = self.dir_stack.last_mut() {
                    d.link_opts.extend(opts);
                }
            }

            "set_target_properties" => self.cmd_set_target_properties(&args),
            "set_property" => self.cmd_set_property(&args),
            "get_target_property" => {
                if args.len() >= 3 {
                    let val = self
                        .targets
                        .get(&args[1])
                        .and_then(|t| t.props.get(&args[2]))
                        .cloned()
                        .unwrap_or_else(|| format!("{}-NOTFOUND", args[0]));
                    self.set_var(&args[0], val);
                }
            }

            "find_package" => self.cmd_find_package(&args)?,
            "find_program" => self.cmd_find_program(&args),
            "find_library" | "find_path" | "find_file" => {
                if let Some(var) = args.first() {
                    if self.get_var(var).is_none() {
                        self.set_var(var, format!("{var}-NOTFOUND"));
                    }
                }
            }

            "enable_testing" => self.testing_enabled = true,
            "add_test" => self.cmd_add_test(&args),
            "message" => self.cmd_message(&args)?,

            // Explicit bridge triggers for heavy CMake-specific features
            "add_custom_command"
            | "add_custom_target"
            | "externalproject_add"
            | "fetchcontent_declare"
            | "fetchcontent_makeavailable"
            | "fetchcontent_populate"
            | "try_compile"
            | "try_run"
            | "execute_process"
            | "check_symbol_exists"
            | "check_function_exists"
            | "check_c_source_compiles"
            | "check_cxx_source_compiles"
            | "generate_export_header" => {
                return Err(EvalErr::Bridge(format!("uses CMake command `{name}()`")));
            }

            _ => {
                // Unknown custom command: bridge cleanly so nothing is silently dropped
                return Err(EvalErr::Bridge(format!("uses unsupported CMake command `{name}()`")));
            }
        }
        Ok(Flow::Next)
    }

    fn bind_call_args(&mut self, params: &[String], args: &[String]) {
        self.set_var("ARGC", args.len().to_string());
        self.set_var("ARGV", args.join(";"));
        for (idx, a) in args.iter().enumerate() {
            self.set_var(&format!("ARGV{idx}"), a.clone());
        }
        for (idx, p) in params.iter().enumerate() {
            self.set_var(p, args.get(idx).cloned().unwrap_or_default());
        }
        let extra = if args.len() > params.len() { args[params.len()..].join(";") } else { String::new() };
        self.set_var("ARGN", extra);
    }

    fn cmd_parse_arguments(&mut self, args: &[String]) {
        if args.len() < 4 {
            return;
        }
        let prefix = &args[0];
        let options: HashSet<&str> = args[1].split(';').filter(|s| !s.is_empty()).collect();
        let one_val: HashSet<&str> = args[2].split(';').filter(|s| !s.is_empty()).collect();
        let multi_val: HashSet<&str> = args[3].split(';').filter(|s| !s.is_empty()).collect();

        for o in &options {
            self.set_var(&format!("{prefix}_{o}"), "FALSE".into());
        }
        let mut unparsed = Vec::new();
        let mut cur_multi: Option<String> = None;
        let mut i = 4usize;
        while i < args.len() {
            let tok = args[i].as_str();
            if options.contains(tok) {
                self.set_var(&format!("{prefix}_{tok}"), "TRUE".into());
                cur_multi = None;
            } else if one_val.contains(tok) {
                cur_multi = None;
                if i + 1 < args.len() {
                    self.set_var(&format!("{prefix}_{tok}"), args[i + 1].clone());
                    i += 1;
                }
            } else if multi_val.contains(tok) {
                cur_multi = Some(format!("{prefix}_{tok}"));
            } else if let Some(ref key) = cur_multi {
                let mut prev = self.get_var(key).unwrap_or_default();
                if !prev.is_empty() {
                    prev.push(';');
                }
                prev.push_str(tok);
                self.set_var(key, prev);
            } else {
                unparsed.push(tok.to_string());
            }
            i += 1;
        }
        self.set_var(&format!("{prefix}_UNPARSED_ARGUMENTS"), unparsed.join(";"));
    }

    fn cmd_project(&mut self, args: &[String]) {
        let Some(name) = args.first() else {
            return;
        };
        if self.project_name.is_empty() {
            self.project_name = name.clone();
        }
        self.set_var("PROJECT_NAME", name.clone());
        let cur_src = self.cur_src_dir();
        let cur_bin = self.cur_bin_dir();
        self.set_var("PROJECT_SOURCE_DIR", cur_src.clone());
        self.set_var("PROJECT_BINARY_DIR", cur_bin.clone());
        self.set_var(&format!("{name}_SOURCE_DIR"), cur_src);
        self.set_var(&format!("{name}_BINARY_DIR"), cur_bin);
        if self.cur_src_dir() == self.root_src {
            self.set_var("CMAKE_PROJECT_NAME", name.clone());
        }

        let mut langs = Vec::new();
        let mut saw_langs = false;
        let mut i = 1usize;
        while i < args.len() {
            match args[i].as_str() {
                "VERSION" => {
                    if let Some(v) = args.get(i + 1) {
                        if self.project_version.is_empty() {
                            self.project_version = v.clone();
                        }
                        self.set_var("PROJECT_VERSION", v.clone());
                        self.set_var(&format!("{name}_VERSION"), v.clone());
                        let parts: Vec<&str> = v.split('.').collect();
                        for (idx, k) in ["MAJOR", "MINOR", "PATCH", "TWEAK"].iter().enumerate() {
                            if let Some(p) = parts.get(idx) {
                                self.set_var(&format!("PROJECT_VERSION_{k}"), (*p).to_string());
                                self.set_var(&format!("{name}_VERSION_{k}"), (*p).to_string());
                            }
                        }
                        i += 2;
                        continue;
                    }
                }
                "DESCRIPTION" | "HOMEPAGE_URL" => {
                    i += 2;
                    continue;
                }
                "LANGUAGES" => {
                    saw_langs = true;
                    i += 1;
                    while i < args.len()
                        && !matches!(args[i].as_str(), "VERSION" | "DESCRIPTION" | "HOMEPAGE_URL")
                    {
                        if args[i] != "NONE" {
                            langs.push(args[i].clone());
                        }
                        i += 1;
                    }
                    continue;
                }
                other => {
                    saw_langs = true;
                    if other != "NONE" {
                        langs.push(other.to_string());
                    }
                }
            }
            i += 1;
        }
        if !saw_langs {
            langs.push("C".into());
            langs.push("CXX".into());
        }
        for l in langs {
            if !self.languages.iter().any(|x| x.eq_ignore_ascii_case(&l)) {
                self.languages.push(l);
            }
        }
    }

    fn cmd_set(&mut self, args: &[String]) {
        if args.is_empty() {
            return;
        }
        let var = &args[0];
        if args.len() == 1 {
            self.unset_var(var, false);
            return;
        }
        let parent_scope = args.last().is_some_and(|s| s == "PARENT_SCOPE");
        if let Some(cache_idx) = args.iter().position(|s| s == "CACHE") {
            let force = args.iter().any(|s| s == "FORCE");
            let val = args[1..cache_idx].join(";");
            if force || !self.cache.contains_key(var) {
                self.cache.insert(var.clone(), val);
            }
            return;
        }
        let end = if parent_scope { args.len() - 1 } else { args.len() };
        let val = args[1..end].join(";");
        if parent_scope {
            self.set_parent_var(var, val);
        } else {
            self.set_var(var, val);
        }
    }

    fn cmd_list(&mut self, args: &[String]) -> Ev<()> {
        if args.len() < 2 {
            return Ok(());
        }
        let sub = args[0].as_str();
        let var = &args[1];
        let mut items: Vec<String> = self
            .get_var(var)
            .map(|v| if v.is_empty() { vec![] } else { v.split(';').map(String::from).collect() })
            .unwrap_or_default();

        match sub {
            "APPEND" => {
                items.extend(args[2..].iter().cloned());
                self.set_var(var, items.join(";"));
            }
            "PREPEND" => {
                let mut next = args[2..].to_vec();
                next.extend(items);
                self.set_var(var, next.join(";"));
            }
            "LENGTH" => {
                if let Some(out) = args.get(2) {
                    self.set_var(out, items.len().to_string());
                }
            }
            "GET" => {
                if args.len() >= 4 {
                    let out = args.last().unwrap();
                    let mut picked = Vec::new();
                    for idx_s in &args[2..args.len() - 1] {
                        if let Ok(idx) = idx_s.parse::<isize>() {
                            let u = if idx < 0 { items.len() as isize + idx } else { idx };
                            if u >= 0 && (u as usize) < items.len() {
                                picked.push(items[u as usize].clone());
                            }
                        }
                    }
                    self.set_var(out, picked.join(";"));
                }
            }
            "FIND" => {
                if args.len() >= 4 {
                    let found = items.iter().position(|x| x == &args[2]).map(|i| i as isize).unwrap_or(-1);
                    self.set_var(&args[3], found.to_string());
                }
            }
            "REMOVE_ITEM" => {
                let drop_set: HashSet<&str> = args[2..].iter().map(String::as_str).collect();
                items.retain(|x| !drop_set.contains(x.as_str()));
                self.set_var(var, items.join(";"));
            }
            "REMOVE_DUPLICATES" => {
                let mut seen = HashSet::new();
                items.retain(|x| seen.insert(x.clone()));
                self.set_var(var, items.join(";"));
            }
            "REMOVE_AT" => {
                let mut idxs: Vec<usize> = args[2..]
                    .iter()
                    .filter_map(|s| s.parse::<isize>().ok())
                    .filter_map(|i| {
                        let u = if i < 0 { items.len() as isize + i } else { i };
                        (u >= 0 && (u as usize) < items.len()).then_some(u as usize)
                    })
                    .collect();
                idxs.sort_unstable();
                idxs.dedup();
                for idx in idxs.into_iter().rev() {
                    items.remove(idx);
                }
                self.set_var(var, items.join(";"));
            }
            "FILTER" => {
                if args.len() >= 5 && args[3] == "REGEX" {
                    let include = args[2] == "INCLUDE";
                    let pat = &args[4];
                    items.retain(|x| simple_regex_match(pat, x) == include);
                    self.set_var(var, items.join(";"));
                }
            }
            "JOIN" => {
                if args.len() >= 4 {
                    self.set_var(&args[3], items.join(&args[2]));
                }
            }
            "SORT" => {
                items.sort();
                self.set_var(var, items.join(";"));
            }
            "REVERSE" => {
                items.reverse();
                self.set_var(var, items.join(";"));
            }
            "TRANSFORM" => {
                if let Some(action) = args.get(2) {
                    match action.as_str() {
                        "PREPEND" if args.len() >= 4 => {
                            for it in &mut items {
                                *it = format!("{}{}", args[3], it);
                            }
                            self.set_var(var, items.join(";"));
                        }
                        "APPEND" if args.len() >= 4 => {
                            for it in &mut items {
                                it.push_str(&args[3]);
                            }
                            self.set_var(var, items.join(";"));
                        }
                        "TOLOWER" => {
                            for it in &mut items {
                                *it = it.to_ascii_lowercase();
                            }
                            self.set_var(var, items.join(";"));
                        }
                        "TOUPPER" => {
                            for it in &mut items {
                                *it = it.to_ascii_uppercase();
                            }
                            self.set_var(var, items.join(";"));
                        }
                        _ => {}
                    }
                }
            }
            _ => return Err(EvalErr::Bridge(format!("unsupported list({sub}) subcommand"))),
        }
        Ok(())
    }

    fn cmd_string(&mut self, args: &[String]) -> Ev<()> {
        if args.len() < 3 {
            return Ok(());
        }
        match args[0].as_str() {
            "TOLOWER" => self.set_var(&args[2], args[1].to_ascii_lowercase()),
            "TOUPPER" => self.set_var(&args[2], args[1].to_ascii_uppercase()),
            "LENGTH" => self.set_var(&args[2], args[1].len().to_string()),
            "STRIP" => self.set_var(&args[2], args[1].trim().to_string()),
            "CONCAT" => self.set_var(&args[1], args[2..].concat()),
            "APPEND" => {
                let mut v = self.get_var(&args[1]).unwrap_or_default();
                for s in &args[2..] {
                    v.push_str(s);
                }
                self.set_var(&args[1], v);
            }
            "PREPEND" => {
                let mut v = args[2..].concat();
                v.push_str(&self.get_var(&args[1]).unwrap_or_default());
                self.set_var(&args[1], v);
            }
            "JOIN" if args.len() >= 4 => self.set_var(&args[2], args[3..].join(&args[1])),
            "REPLACE" if args.len() >= 5 => {
                let input = args[4..].concat();
                self.set_var(&args[3], input.replace(&args[1], &args[2]));
            }
            "FIND" if args.len() >= 4 => {
                let idx = args[1].find(&args[2]).map(|i| i as isize).unwrap_or(-1);
                self.set_var(&args[3], idx.to_string());
            }
            "SUBSTRING" if args.len() >= 5 => {
                let s = &args[1];
                let begin = args[2].parse::<usize>().unwrap_or(0).min(s.len());
                let len = args[3].parse::<isize>().unwrap_or(-1);
                let out = if len < 0 {
                    s[begin..].to_string()
                } else {
                    s[begin..(begin + len as usize).min(s.len())].to_string()
                };
                self.set_var(&args[4], out);
            }
            "CONFIGURE" => {
                self.set_var(&args[2], self.expand_str(&args[1]));
            }
            "REGEX" if args.len() >= 5 => {
                let mode = args[1].as_str();
                match mode {
                    "MATCH" => {
                        let input = args[4..].concat();
                        let matched = simple_regex_find(&args[2], &input).unwrap_or_default();
                        self.set_var(&args[3], matched);
                    }
                    "REPLACE" if args.len() >= 6 => {
                        let input = args[5..].concat();
                        let replaced = simple_regex_replace(&args[2], &args[3], &input);
                        self.set_var(&args[4], replaced);
                    }
                    _ => return Err(EvalErr::Bridge(format!("unsupported string(REGEX {mode})"))),
                }
            }
            other => return Err(EvalErr::Bridge(format!("unsupported string({other})"))),
        }
        Ok(())
    }

    fn cmd_math(&mut self, args: &[String]) -> Ev<()> {
        if args.len() >= 3 && args[0] == "EXPR" {
            let val = eval_math_expr(&args[2]).map_err(|e| EvalErr::Bridge(format!("math(EXPR): {e}")))?;
            self.set_var(&args[1], val.to_string());
        }
        Ok(())
    }

    fn cmd_file(&mut self, args: &[String]) -> Ev<()> {
        if args.is_empty() {
            return Ok(());
        }
        match args[0].as_str() {
            "GLOB" | "GLOB_RECURSE" => {
                if args.len() < 3 {
                    return Ok(());
                }
                let recurse = args[0] == "GLOB_RECURSE";
                let var = &args[1];
                let mut rel_base: Option<String> = None;
                let mut i = 2usize;
                while i < args.len() {
                    match args[i].as_str() {
                        "CONFIGURE_DEPENDS" | "FOLLOW_SYMLINKS" => i += 1,
                        "LIST_DIRECTORIES" => i += 2,
                        "RELATIVE" => {
                            rel_base = args.get(i + 1).map(|p| self.resolve_path(p));
                            i += 2;
                        }
                        _ => break,
                    }
                }
                let mut found = Vec::new();
                for pat in &args[i..] {
                    let full_pat = self.resolve_path(pat);
                    collect_glob(&full_pat, recurse, &mut found);
                }
                found.sort();
                found.dedup();
                if let Some(base) = rel_base {
                    found = found
                        .into_iter()
                        .map(|p| relative(&p, &base).unwrap_or(p))
                        .collect();
                }
                self.set_var(var, found.join(";"));
            }
            "READ" if args.len() >= 3 => {
                let p = self.resolve_path(&args[1]);
                let content = read(&p).unwrap_or_default();
                self.set_var(&args[2], content);
            }
            "WRITE" | "APPEND" if args.len() >= 3 => {
                let p = self.resolve_path(&args[1]);
                let content = args[2..].concat();
                if args[0] == "APPEND" {
                    let mut existing = read(&p).unwrap_or_default();
                    existing.push_str(&content);
                    write_if_changed(&p, &existing).map_err(EvalErr::Fatal)?;
                } else {
                    write_if_changed(&p, &content).map_err(EvalErr::Fatal)?;
                }
            }
            "MAKE_DIRECTORY" => {
                for d in &args[1..] {
                    mkdir(&self.resolve_path(d)).map_err(EvalErr::Fatal)?;
                }
            }
            "TO_CMAKE_PATH" | "TO_NATIVE_PATH" if args.len() >= 3 => {
                let p = if args[0] == "TO_CMAKE_PATH" { slashes(&args[1]) } else { args[1].clone() };
                self.set_var(&args[2], p);
            }
            "RELATIVE_PATH" if args.len() >= 4 => {
                let base = self.resolve_path(&args[2]);
                let path = self.resolve_path(&args[3]);
                self.set_var(&args[1], relative(&path, &base).unwrap_or(path));
            }
            "REAL_PATH" if args.len() >= 3 => {
                self.set_var(&args[2], self.resolve_path(&args[1]));
            }
            "COPY" => {
                // Simple single-file copy into DESTINATION
                if let Some(dest_idx) = args.iter().position(|a| a == "DESTINATION") {
                    if let Some(dest_dir) = args.get(dest_idx + 1) {
                        let dest_abs = self.resolve_path(dest_dir);
                        mkdir(&dest_abs).map_err(EvalErr::Fatal)?;
                        for src_arg in &args[1..dest_idx] {
                            let src_abs = self.resolve_path(src_arg);
                            if is_file(&src_abs) {
                                let dst = join(&dest_abs, basename(&src_abs));
                                let _ = std::fs::copy(&src_abs, &dst);
                            }
                        }
                    }
                }
            }
            other => return Err(EvalErr::Bridge(format!("unsupported file({other})"))),
        }
        Ok(())
    }

    fn cmd_configure_file(&mut self, args: &[String]) -> Ev<()> {
        if args.len() < 2 {
            return Ok(());
        }
        let src_path = self.resolve_path(&args[0]);
        let dst_raw = slashes(&args[1]);
        let dst_path = if is_abs(&dst_raw) {
            normalize(&dst_raw)
        } else {
            normalize(&join(&self.cur_bin_dir(), &dst_raw))
        };
        let copy_only = args.iter().any(|a| a == "COPYONLY");
        let at_only = args.iter().any(|a| a == "@ONLY");

        let input = read(&src_path).map_err(EvalErr::Fatal)?;
        if !self.files_read.contains(&src_path) {
            self.files_read.push(src_path);
        }
        let output = if copy_only {
            input
        } else {
            self.render_configure_file(&input, at_only)
        };
        write_if_changed(&dst_path, &output).map_err(EvalErr::Fatal)?;
        Ok(())
    }

    fn render_configure_file(&self, input: &str, at_only: bool) -> String {
        let mut out = String::with_capacity(input.len());
        for line in input.split_inclusive('\n') {
            let trimmed = line.trim_start();
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let core = trimmed.strip_suffix(ending).unwrap_or(trimmed);
            if let Some(rest) = core.strip_prefix("#cmakedefine01 ") {
                let var = rest.trim();
                let val = if self.get_var(var).is_some_and(|v| is_truthy(&v)) { "1" } else { "0" };
                out.push_str(&format!("#define {var} {val}{ending}"));
                continue;
            }
            if let Some(rest) = core.strip_prefix("#cmakedefine ") {
                let mut parts = rest.trim().splitn(2, char::is_whitespace);
                let var = parts.next().unwrap_or("");
                let tail = parts.next().unwrap_or("").trim();
                if self.get_var(var).is_some_and(|v| is_truthy(&v)) {
                    if tail.is_empty() {
                        out.push_str(&format!("#define {var}{ending}"));
                    } else {
                        let rendered_tail = self.subst_config_line(tail, at_only);
                        out.push_str(&format!("#define {var} {rendered_tail}{ending}"));
                    }
                } else {
                    out.push_str(&format!("/* #undef {var} */{ending}"));
                }
                continue;
            }
            out.push_str(&self.subst_config_line(line, at_only));
        }
        out
    }

    fn subst_config_line(&self, line: &str, at_only: bool) -> String {
        let mut s = line.to_string();
        // Replace @VAR@
        let mut out = String::with_capacity(s.len());
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'@' {
                if let Some(rel) = s[i + 1..].find('@') {
                    let cand = &s[i + 1..i + 1 + rel];
                    if !cand.is_empty() && cand.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        if let Some(v) = self.get_var(cand) {
                            out.push_str(&v);
                        }
                        i = i + 2 + rel;
                        continue;
                    }
                }
            }
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        s = out;
        if !at_only {
            s = self.expand_str(&s);
        }
        s
    }

    fn cmd_get_filename_component(&mut self, args: &[String]) {
        if args.len() < 3 {
            return;
        }
        let var = &args[0];
        let path = slashes(&args[1]);
        let mode = args[2].as_str();
        let val = match mode {
            "DIRECTORY" | "PATH" => dirname(&path).to_string(),
            "NAME" => basename(&path).to_string(),
            "EXT" => {
                let b = basename(&path);
                b.find('.').map(|i| b[i..].to_string()).unwrap_or_default()
            }
            "LAST_EXT" => {
                let e = ext(&path);
                if e.is_empty() { String::new() } else { format!(".{e}") }
            }
            "NAME_WE" => {
                let b = basename(&path);
                b.find('.').map(|i| b[..i].to_string()).unwrap_or_else(|| b.to_string())
            }
            "NAME_WLE" => stem(&path).to_string(),
            "ABSOLUTE" | "REALPATH" => self.resolve_path(&path),
            _ => path,
        };
        self.set_var(var, val);
    }

    fn cmd_include(&mut self, args: &[String]) -> Ev<()> {
        let Some(target) = args.first() else {
            return Ok(());
        };
        let optional = args.iter().any(|a| a == "OPTIONAL");
        // Built-in standard CMake modules
        match target.as_str() {
            "GNUInstallDirs" => {
                for (k, v) in [
                    ("CMAKE_INSTALL_BINDIR", "bin"),
                    ("CMAKE_INSTALL_LIBDIR", "lib"),
                    ("CMAKE_INSTALL_INCLUDEDIR", "include"),
                    ("CMAKE_INSTALL_DATADIR", "share"),
                    ("CMAKE_INSTALL_DATAROOTDIR", "share"),
                ] {
                    self.set_var(k, v.into());
                }
                return Ok(());
            }
            "CTest" => {
                self.testing_enabled = true;
                if self.get_var("BUILD_TESTING").is_none() {
                    self.cache.insert("BUILD_TESTING".into(), "ON".into());
                }
                return Ok(());
            }
            "CMakePackageConfigHelpers" | "FeatureSummary" | "CMakeDependentOption" => {
                return Ok(());
            }
            "FetchContent" | "ExternalProject" | "GenerateExportHeader" | "CheckCXXSourceCompiles"
            | "CheckCSourceCompiles" | "CheckSymbolExists" | "CheckFunctionExists" => {
                return Err(EvalErr::Bridge(format!("includes CMake module `{target}`")));
            }
            _ => {}
        }

        // Local file or CMAKE_MODULE_PATH lookup
        let mut candidates = vec![self.resolve_path(target)];
        if !target.ends_with(".cmake") {
            candidates.push(self.resolve_path(&format!("{target}.cmake")));
        }
        if let Some(mp) = self.get_var("CMAKE_MODULE_PATH") {
            for dir in mp.split(';').filter(|s| !s.is_empty()) {
                let d = self.resolve_path(dir);
                candidates.push(join(&d, target));
                if !target.ends_with(".cmake") {
                    candidates.push(join(&d, &format!("{target}.cmake")));
                }
            }
        }
        if let Some(found) = candidates.into_iter().find(|p| is_file(p)) {
            self.run_file(&found)
        } else if optional {
            Ok(())
        } else {
            Err(EvalErr::Bridge(format!("cannot locate included CMake module `{target}`")))
        }
    }

    fn cmd_add_subdirectory(&mut self, args: &[String]) -> Ev<()> {
        let Some(src_sub) = args.first() else {
            return Ok(());
        };
        let next_src = self.resolve_path(src_sub);
        let next_bin = if let Some(b) = args.get(1).filter(|s| *s != "EXCLUDE_FROM_ALL") {
            let b = slashes(b);
            if is_abs(&b) { normalize(&b) } else { normalize(&join(&self.cur_bin_dir(), &b)) }
        } else {
            normalize(&join(&self.cur_bin_dir(), &slashes(src_sub)))
        };
        let cmakelists = join(&next_src, "CMakeLists.txt");
        if !is_file(&cmakelists) {
            return Err(EvalErr::Fatal(format!("add_subdirectory: `{cmakelists}` does not exist")));
        }

        self.scopes.push(HashMap::new());
        self.set_var("CMAKE_CURRENT_SOURCE_DIR", next_src);
        self.set_var("CMAKE_CURRENT_BINARY_DIR", next_bin);
        let inherited = self.dir_stack.last().cloned().unwrap_or_default();
        self.dir_stack.push(inherited);

        let res = self.run_file(&cmakelists);
        self.dir_stack.pop();
        self.scopes.pop();
        res
    }

    fn new_target(&self, name: &str, kind: CmakeKind) -> CmakeTarget {
        let defaults = self.dir_stack.last().cloned().unwrap_or_default();
        CmakeTarget {
            name: name.to_string(),
            kind: Some(kind),
            alias_of: None,
            subdir: self.cur_subdir(),
            src_dir: self.cur_src_dir(),
            bin_dir: self.cur_bin_dir(),
            exclude_from_all: false,
            sources: vec![],
            include_dirs: defaults.include_dirs,
            compile_defs: defaults.compile_defs,
            compile_opts: defaults.compile_opts,
            link_libs: defaults.link_libs,
            link_opts: defaults.link_opts,
            iface_sources: vec![],
            iface_include_dirs: vec![],
            iface_compile_defs: vec![],
            iface_compile_opts: vec![],
            iface_link_libs: vec![],
            iface_link_opts: vec![],
            props: HashMap::new(),
        }
    }

    fn register_target(&mut self, t: CmakeTarget) {
        let name = t.name.clone();
        if !self.targets.contains_key(&name) {
            self.target_order.push(name.clone());
        }
        self.targets.insert(name, t);
    }

    fn cmd_add_executable(&mut self, args: &[String]) {
        let Some(name) = args.first() else {
            return;
        };
        if args.get(1).is_some_and(|s| s == "ALIAS") {
            let mut t = self.new_target(name, CmakeKind::Alias);
            t.alias_of = args.get(2).cloned();
            self.register_target(t);
            return;
        }
        if args.iter().any(|s| s == "IMPORTED") {
            let t = self.new_target(name, CmakeKind::Imported);
            self.register_target(t);
            return;
        }
        let mut t = self.new_target(name, CmakeKind::Executable);
        for a in &args[1..] {
            match a.as_str() {
                "WIN32" => {
                    t.props.insert("WIN32_EXECUTABLE".into(), "ON".into());
                }
                "MACOSX_BUNDLE" => {}
                "EXCLUDE_FROM_ALL" => t.exclude_from_all = true,
                src => {
                    let expanded = self.eval_genex(src, None);
                    if !expanded.is_empty() {
                        t.sources.push(self.resolve_source_path(&expanded, &t.src_dir));
                    }
                }
            }
        }
        self.register_target(t);
    }

    fn cmd_add_library(&mut self, args: &[String]) {
        let Some(name) = args.first() else {
            return;
        };
        if args.get(1).is_some_and(|s| s == "ALIAS") {
            let mut t = self.new_target(name, CmakeKind::Alias);
            t.alias_of = args.get(2).cloned();
            self.register_target(t);
            return;
        }
        let mut idx = 1usize;
        let default_kind = if self.get_var("BUILD_SHARED_LIBS").is_some_and(|v| is_truthy(&v)) {
            CmakeKind::Shared
        } else {
            CmakeKind::Static
        };
        let mut kind = default_kind;
        if let Some(k) = args.get(idx) {
            match k.as_str() {
                "STATIC" => {
                    kind = CmakeKind::Static;
                    idx += 1;
                }
                "SHARED" => {
                    kind = CmakeKind::Shared;
                    idx += 1;
                }
                "MODULE" => {
                    kind = CmakeKind::Module;
                    idx += 1;
                }
                "OBJECT" => {
                    kind = CmakeKind::Object;
                    idx += 1;
                }
                "INTERFACE" => {
                    kind = CmakeKind::Interface;
                    idx += 1;
                }
                "UNKNOWN" => {
                    kind = CmakeKind::Imported;
                    idx += 1;
                }
                _ => {}
            }
        }
        if args[idx..].iter().any(|s| s == "IMPORTED") {
            let t = self.new_target(name, CmakeKind::Imported);
            self.register_target(t);
            return;
        }
        let mut t = self.new_target(name, kind);
        for a in &args[idx..] {
            match a.as_str() {
                "EXCLUDE_FROM_ALL" => t.exclude_from_all = true,
                "GLOBAL" => {}
                src => {
                    let expanded = self.eval_genex(src, None);
                    if !expanded.is_empty() {
                        t.sources.push(self.resolve_source_path(&expanded, &t.src_dir));
                    }
                }
            }
        }
        self.register_target(t);
    }

    fn resolve_source_path(&self, raw: &str, target_src_dir: &str) -> String {
        if raw.starts_with("__KAON_OBJ_TARGET__:") {
            return raw.to_string();
        }
        let p = slashes(raw);
        if is_abs(&p) {
            normalize(&p)
        } else {
            normalize(&join(target_src_dir, &p))
        }
    }

    fn cmd_target_prop_list(&mut self, args: &[String], which: TargetList) {
        let Some(name) = args.first() else {
            return;
        };
        let resolved_name = self.resolve_alias(name);
        let cur_src = self.cur_src_dir();
        let mut vis = Visibility::Public;
        let mut system = false;

        // Evaluate genexes up front before mutably borrowing target
        let mut items: Vec<(Visibility, bool, String)> = Vec::new();
        for a in &args[1..] {
            match a.as_str() {
                "PRIVATE" => vis = Visibility::Private,
                "PUBLIC" => vis = Visibility::Public,
                "INTERFACE" => vis = Visibility::Interface,
                "SYSTEM" => system = true,
                "BEFORE" | "AFTER" => {}
                "FILE_SET" | "HEADERS" | "BASE_DIRS" | "FILES" | "TYPE" => {}
                raw => {
                    let evaled = self.eval_genex(raw, None);
                    for piece in evaled.split(';').filter(|s| !s.is_empty()) {
                        items.push((vis, system, piece.to_string()));
                    }
                }
            }
        }

        let Some(t) = self.targets.get_mut(&resolved_name) else {
            return;
        };
        for (v, is_sys, val) in items {
            let add_priv = matches!(v, Visibility::Private | Visibility::Public);
            let add_iface = matches!(v, Visibility::Public | Visibility::Interface);
            match which {
                TargetList::Sources => {
                    let p = if val.starts_with("__KAON_OBJ_TARGET__:") {
                        val
                    } else {
                        let s = slashes(&val);
                        if is_abs(&s) { normalize(&s) } else { normalize(&join(&cur_src, &s)) }
                    };
                    if add_priv {
                        t.sources.push(p.clone());
                    }
                    if add_iface {
                        t.iface_sources.push(p);
                    }
                }
                TargetList::IncludeDirs => {
                    let s = slashes(&val);
                    let p = if is_abs(&s) { normalize(&s) } else { normalize(&join(&cur_src, &s)) };
                    if add_priv {
                        t.include_dirs.push((p.clone(), is_sys));
                    }
                    if add_iface {
                        t.iface_include_dirs.push((p, is_sys));
                    }
                }
                TargetList::CompileDefs => {
                    let def = val.strip_prefix("-D").or_else(|| val.strip_prefix("/D")).unwrap_or(&val).to_string();
                    if add_priv {
                        t.compile_defs.push(def.clone());
                    }
                    if add_iface {
                        t.iface_compile_defs.push(def);
                    }
                }
                TargetList::CompileOpts => {
                    if add_priv {
                        t.compile_opts.push(val.clone());
                    }
                    if add_iface {
                        t.iface_compile_opts.push(val);
                    }
                }
                TargetList::LinkLibs => {
                    if add_priv {
                        t.link_libs.push(val.clone());
                    }
                    if add_iface {
                        t.iface_link_libs.push(val);
                    }
                }
                TargetList::LinkOpts => {
                    if add_priv {
                        t.link_opts.push(val.clone());
                    }
                    if add_iface {
                        t.iface_link_opts.push(val);
                    }
                }
            }
        }
    }

    fn cmd_target_compile_features(&mut self, args: &[String]) {
        let Some(name) = args.first() else {
            return;
        };
        let resolved = self.resolve_alias(name);
        let Some(t) = self.targets.get_mut(&resolved) else {
            return;
        };
        for a in &args[1..] {
            if let Some(std_num) = a.strip_prefix("cxx_std_") {
                t.props.insert("CXX_STANDARD".into(), std_num.to_string());
            } else if let Some(std_num) = a.strip_prefix("c_std_") {
                t.props.insert("C_STANDARD".into(), std_num.to_string());
            }
        }
    }

    fn cmd_set_target_properties(&mut self, args: &[String]) {
        let Some(prop_idx) = args.iter().position(|a| a == "PROPERTIES") else {
            return;
        };
        let targets = &args[..prop_idx];
        let pairs = &args[prop_idx + 1..];
        for tgt in targets {
            let resolved = self.resolve_alias(tgt);
            if let Some(t) = self.targets.get_mut(&resolved) {
                let mut i = 0;
                while i + 1 < pairs.len() {
                    t.props.insert(pairs[i].clone(), pairs[i + 1].clone());
                    i += 2;
                }
            }
        }
    }

    fn cmd_set_property(&mut self, args: &[String]) {
        if args.is_empty() {
            return;
        }
        if args[0] == "TARGET" {
            let Some(prop_idx) = args.iter().position(|a| a == "PROPERTY") else {
                return;
            };
            let append = args.iter().any(|a| a == "APPEND" || a == "APPEND_STRING");
            let tgt_names = &args[1..prop_idx];
            if prop_idx + 1 >= args.len() {
                return;
            }
            let prop_name = &args[prop_idx + 1];
            let val = args[prop_idx + 2..].join(";");
            for tgt in tgt_names {
                if matches!(tgt.as_str(), "APPEND" | "APPEND_STRING") {
                    continue;
                }
                let resolved = self.resolve_alias(tgt);
                if let Some(t) = self.targets.get_mut(&resolved) {
                    if append {
                        let entry = t.props.entry(prop_name.clone()).or_default();
                        if !entry.is_empty() && !val.is_empty() {
                            entry.push(';');
                        }
                        entry.push_str(&val);
                    } else {
                        t.props.insert(prop_name.clone(), val.clone());
                    }
                }
            }
        }
    }

    fn cmd_find_package(&mut self, args: &[String]) -> Ev<()> {
        let Some(pkg) = args.first() else {
            return Ok(());
        };
        let required = args.iter().any(|a| a == "REQUIRED");
        if pkg == "Threads" {
            self.set_var("Threads_FOUND", "TRUE".into());
            self.set_var("CMAKE_USE_PTHREADS_INIT", if self.is_windows { "0" } else { "1" }.into());
            let mut t = self.new_target("Threads::Threads", CmakeKind::Interface);
            if !self.is_windows {
                t.iface_compile_opts.push("-pthread".into());
                t.iface_link_opts.push("-pthread".into());
            }
            self.register_target(t);
            return Ok(());
        }
        if pkg == "PkgConfig" {
            if let Some(pc) = which("pkg-config") {
                self.set_var("PkgConfig_FOUND", "TRUE".into());
                self.set_var("PKG_CONFIG_EXECUTABLE", pc);
                return Ok(());
            }
        }
        // Try pkg-config for common C/C++ libraries
        if let Some((cflags, libs)) = query_pkg_config(&pkg.to_ascii_lowercase()) {
            self.set_var(&format!("{pkg}_FOUND"), "TRUE".into());
            self.set_var(&format!("{}_FOUND", pkg.to_ascii_uppercase()), "TRUE".into());
            let mut t = self.new_target(&format!("{pkg}::{pkg}"), CmakeKind::Interface);
            for f in cflags {
                if let Some(inc) = f.strip_prefix("-I") {
                    t.iface_include_dirs.push((slashes(inc), true));
                } else if let Some(def) = f.strip_prefix("-D") {
                    t.iface_compile_defs.push(def.to_string());
                } else {
                    t.iface_compile_opts.push(f);
                }
            }
            for l in libs {
                t.iface_link_opts.push(l);
            }
            self.register_target(t);
            return Ok(());
        }
        if required {
            return Err(EvalErr::Bridge(format!("find_package({pkg} REQUIRED) needs CMake package discovery")));
        }
        self.set_var(&format!("{pkg}_FOUND"), "FALSE".into());
        Ok(())
    }

    fn cmd_find_program(&mut self, args: &[String]) {
        if args.len() < 2 {
            return;
        }
        let var = &args[0];
        for cand in &args[1..] {
            if matches!(cand.as_str(), "NAMES" | "HINTS" | "PATHS" | "REQUIRED" | "NO_DEFAULT_PATH") {
                continue;
            }
            if let Some(p) = which(cand) {
                self.set_var(var, p);
                return;
            }
        }
        self.set_var(var, format!("{var}-NOTFOUND"));
    }

    fn cmd_add_test(&mut self, args: &[String]) {
        if args.len() < 2 {
            return;
        }
        let (name, cmd, workdir) = if args[0] == "NAME" {
            let name = args.get(1).cloned().unwrap_or_default();
            let mut cmd = Vec::new();
            let mut workdir = self.cur_bin_dir();
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "COMMAND" => {
                        i += 1;
                        while i < args.len()
                            && !matches!(args[i].as_str(), "WORKING_DIRECTORY" | "CONFIGURATIONS" | "COMMAND_EXPAND_LISTS")
                        {
                            cmd.push(self.eval_genex(&args[i], None));
                            i += 1;
                        }
                    }
                    "WORKING_DIRECTORY" => {
                        if let Some(d) = args.get(i + 1) {
                            workdir = self.resolve_path(d);
                        }
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            (name, cmd, workdir)
        } else {
            let name = args[0].clone();
            let cmd = args[1..].iter().map(|a| self.eval_genex(a, None)).collect();
            (name, cmd, self.cur_bin_dir())
        };
        if !name.is_empty() && !cmd.is_empty() {
            self.tests.push(CmakeTest { name, cmd, workdir });
        }
    }

    fn cmd_message(&self, args: &[String]) -> Ev<()> {
        if args.is_empty() {
            return Ok(());
        }
        match args[0].as_str() {
            "FATAL_ERROR" | "SEND_ERROR" => {
                Err(EvalErr::Fatal(format!("CMakeLists.txt: {}", args[1..].concat())))
            }
            _ => Ok(()),
        }
    }

    fn resolve_alias(&self, name: &str) -> String {
        let mut cur = name.to_string();
        for _ in 0..8 {
            if let Some(t) = self.targets.get(&cur) {
                if t.kind == Some(CmakeKind::Alias) {
                    if let Some(ref real) = t.alias_of {
                        cur = real.clone();
                        continue;
                    }
                }
            }
            break;
        }
        cur
    }

    // -----------------------------------------------------------------------
    // Direct Lowering into Kaon `Interp` IR
    // -----------------------------------------------------------------------

    fn lower_to_interp(&self, i: &mut Interp) -> Result<(), String> {
        i.project_name = if self.project_name.is_empty() {
            basename(&self.root_src).to_string()
        } else {
            self.project_name.clone()
        };
        i.project_version = self.project_version.clone();

        // Register all CMake files for automatic Kaon regeneration
        for f in &self.files_read {
            let rel = relative(f, &i.src).unwrap_or_else(|| f.clone());
            if !i.regen.contains(&rel) {
                i.regen.push(rel);
            }
        }

        // Apply global C/C++ standard if set in CMakeLists.txt and not overridden on CLI
        if let Some(std_v) = self.get_var("CMAKE_CXX_STANDARD") {
            let mapped = format!("c++{std_v}");
            if !i.opts.given.contains_key("cpp_std") {
                if let Some(opt) = i.opts.all.get_mut("cpp_std") {
                    if let Ok(parsed) = opt.parse("cpp_std", &mapped) {
                        opt.value = parsed;
                    }
                }
            }
        }
        if let Some(std_v) = self.get_var("CMAKE_C_STANDARD") {
            let mapped = format!("c{std_v}");
            if !i.opts.given.contains_key("c_std") {
                if let Some(opt) = i.opts.all.get_mut("c_std") {
                    if let Ok(parsed) = opt.parse("c_std", &mapped) {
                        opt.value = parsed;
                    }
                }
            }
        }

        // Detect compilers for all languages declared or used by sources
        let mut needed_langs: Vec<&'static str> = Vec::new();
        for l in &self.languages {
            let kl = match l.to_ascii_uppercase().as_str() {
                "C" => Some("c"),
                "CXX" => Some("cpp"),
                "OBJC" => Some("objc"),
                "OBJCXX" => Some("objcpp"),
                _ => None,
            };
            if let Some(kl) = kl {
                if !needed_langs.contains(&kl) {
                    needed_langs.push(kl);
                }
            }
        }
        for name in &self.target_order {
            if let Some(t) = self.targets.get(name) {
                for s in &t.sources {
                    if let Some(kl) = lang_of(s) {
                        if !needed_langs.contains(&kl) {
                            needed_langs.push(kl);
                        }
                    }
                }
            }
        }
        if needed_langs.is_empty() {
            needed_langs.push("c");
            needed_langs.push("cpp");
        }
        for kl in needed_langs {
            i.add_language(kl).map_err(|e| e.msg)?;
        }

        // First pass: emit buildable targets in topological/declaration order
        // (libraries first so executables can link Rc<Target>)
        let mut ordered = self.target_order.clone();
        ordered.sort_by_key(|name| match self.targets.get(name).and_then(|t| t.kind) {
            Some(CmakeKind::Static | CmakeKind::Shared | CmakeKind::Module) => 0u8,
            Some(CmakeKind::Executable) => 1u8,
            _ => 2u8,
        });

        let mut built_targets: HashMap<String, Rc<Target>> = HashMap::new();

        for name in &ordered {
            let Some(ct) = self.targets.get(name) else {
                continue;
            };
            let kind = match ct.kind {
                Some(CmakeKind::Executable) => Kind::Executable,
                Some(CmakeKind::Static) => Kind::Static,
                Some(CmakeKind::Shared) => Kind::Shared,
                Some(CmakeKind::Module) => Kind::Module,
                _ => continue,
            };

            let mut eff_sources = Vec::new();
            let mut eff_includes: Vec<(String, bool)> = Vec::new();
            let mut eff_defs = Vec::new();
            let mut eff_copts = Vec::new();
            let mut eff_lopts = Vec::new();
            let mut eff_link_targets: Vec<String> = Vec::new();

            // Direct properties
            eff_sources.extend(ct.sources.iter().cloned());
            eff_includes.extend(ct.include_dirs.iter().cloned());
            eff_defs.extend(ct.compile_defs.iter().cloned());
            eff_copts.extend(ct.compile_opts.iter().cloned());
            eff_lopts.extend(ct.link_opts.iter().cloned());

            // Expand $<TARGET_OBJECTS:objlib> and transitive link_libraries
            let mut visited = HashSet::new();
            visited.insert(ct.name.clone());
            let mut queue: Vec<String> = ct.link_libs.clone();
            // Also inspect sources for __KAON_OBJ_TARGET__:name
            let mut clean_sources = Vec::new();
            for s in eff_sources {
                if let Some(obj_name) = s.strip_prefix("__KAON_OBJ_TARGET__:") {
                    queue.push(obj_name.to_string());
                } else {
                    clean_sources.push(s);
                }
            }
            eff_sources = clean_sources;

            while let Some(dep_raw) = queue.pop() {
                let dep = self.resolve_alias(&dep_raw);
                if let Some(dt) = self.targets.get(&dep) {
                    if !visited.insert(dep.clone()) {
                        continue;
                    }
                    // OBJECT library contributes its sources + private flags directly
                    if dt.kind == Some(CmakeKind::Object) {
                        eff_sources.extend(dt.sources.iter().cloned());
                        eff_includes.extend(dt.include_dirs.iter().cloned());
                        eff_defs.extend(dt.compile_defs.iter().cloned());
                        eff_copts.extend(dt.compile_opts.iter().cloned());
                    }
                    // Transitive INTERFACE / PUBLIC properties
                    eff_sources.extend(dt.iface_sources.iter().cloned());
                    eff_includes.extend(dt.iface_include_dirs.iter().cloned());
                    eff_defs.extend(dt.iface_compile_defs.iter().cloned());
                    eff_copts.extend(dt.iface_compile_opts.iter().cloned());
                    eff_lopts.extend(dt.iface_link_opts.iter().cloned());
                    for next in &dt.iface_link_libs {
                        queue.push(next.clone());
                    }
                    if matches!(dt.kind, Some(CmakeKind::Static | CmakeKind::Shared | CmakeKind::Module)) {
                        eff_link_targets.push(dep);
                    }
                } else if dep_raw.starts_with('-') || dep_raw.starts_with('/') {
                    eff_lopts.push(dep_raw);
                } else if !dep_raw.is_empty() {
                    eff_lopts.push(format!("-l{dep_raw}"));
                }
            }

            // Convert sources into Kaon `File`s (filtering headers that aren't compiled)
            let mut kaon_sources: Vec<File> = Vec::new();
            for s in eff_sources {
                if lang_of(&s).is_none() {
                    continue;
                }
                let (built, rel) = if let Some(r) = relative(&s, &i.build).filter(|r| !r.starts_with("..")) {
                    (true, r)
                } else if let Some(r) = relative(&s, &i.src).filter(|r| !r.starts_with("..")) {
                    (false, r)
                } else {
                    (false, s)
                };
                if !kaon_sources.iter().any(|f| f.built == built && f.path == rel) {
                    kaon_sources.push(File { built, path: rel });
                }
            }

            // Convert include dirs
            let mut kaon_includes: Vec<Rc<IncludeDirs>> = Vec::new();
            let mut seen_inc = HashSet::new();
            for (dir, is_sys) in eff_includes {
                if !seen_inc.insert((dir.clone(), is_sys)) {
                    continue;
                }
                let rel = relative(&dir, &i.src).unwrap_or(dir);
                kaon_includes.push(Rc::new(IncludeDirs {
                    curdir: String::new(),
                    dirs: vec![rel],
                    system: is_sys,
                }));
            }

            // Assemble compile args (shared across C/C++/ObjC/ObjC++)
            let mut common_args = Vec::new();
            let mut seen_def = HashSet::new();
            for d in eff_defs {
                if seen_def.insert(d.clone()) {
                    common_args.push(format!("-D{d}"));
                }
            }
            for o in eff_copts {
                if !common_args.contains(&o) {
                    common_args.push(o);
                }
            }

            let mut lang_args: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
            for &l in LANGS {
                let mut v = common_args.clone();
                if l == "cpp" {
                    if let Some(std_v) = ct.props.get("CXX_STANDARD") {
                        v.push(format!("-std=c++{std_v}"));
                    }
                } else if l == "c" {
                    if let Some(std_v) = ct.props.get("C_STANDARD") {
                        v.push(format!("-std=c{std_v}"));
                    }
                }
                lang_args.insert(l, v);
            }
            lang_args.insert("rust", vec![]);

            let link_with: Vec<Rc<Target>> = eff_link_targets
                .iter()
                .filter_map(|n| built_targets.get(n).cloned())
                .collect();

            let win_subsystem = if ct.props.get("WIN32_EXECUTABLE").is_some_and(|v| is_truthy(v)) {
                "windows".into()
            } else {
                "console".into()
            };

            let out_name = ct.props.get("OUTPUT_NAME").cloned().unwrap_or_else(|| ct.name.clone());
            let filename = default_target_filename(&out_name, kind, i.machine.windows(), i.machine.darwin());

            let target = Rc::new(Target {
                name: ct.name.clone(),
                kind,
                subdir: ct.subdir.clone(),
                filename,
                subproject: String::new(),
                sources: kaon_sources,
                generated: vec![],
                generated_lists: vec![],
                objects: vec![],
                extracted: vec![],
                include_dirs: kaon_includes,
                embed_dirs: vec![],
                implicit_include: true,
                args: lang_args,
                pch: BTreeMap::new(),
                link_args: eff_lopts,
                link_with,
                link_whole: vec![],
                link_depends: vec![],
                deps: vec![],
                overrides: vec![],
                win_subsystem,
                build_by_default: !ct.exclude_from_all,
                pic: ct.props.get("POSITION_INDEPENDENT_CODE").map(|v| is_truthy(v)),
                pie: None,
                native: false,
                rust: None,
            });

            built_targets.insert(ct.name.clone(), target.clone());
            i.targets.push(AnyTarget::Build(target));
        }

        // Lower CTest `add_test()` entries into Kaon's native `Test` runner
        for t in &self.tests {
            let mut cmd_vals = Vec::new();
            for (idx, tok) in t.cmd.iter().enumerate() {
                if let Some(tgt_name) = tok.strip_prefix("__KAON_TARGET_FILE__:") {
                    if let Some(bt) = built_targets.get(&self.resolve_alias(tgt_name)) {
                        cmd_vals.push(Value::Target(bt.clone()));
                        continue;
                    }
                }
                if idx == 0 {
                    if let Some(bt) = built_targets.get(&self.resolve_alias(tok)) {
                        cmd_vals.push(Value::Target(bt.clone()));
                        continue;
                    }
                }
                cmd_vals.push(Value::Str(tok.clone().into()));
            }
            i.tests.push(Test {
                name: t.name.clone(),
                suites: vec![i.project_name.clone()],
                cmd: cmd_vals,
                env: vec![],
                workdir: t.workdir.clone(),
                timeout: 30,
                should_fail: false,
                parallel: true,
                priority: 0,
                depends: vec![],
                is_benchmark: false,
            });
        }

        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Visibility {
    Private,
    Public,
    Interface,
}

#[derive(Clone, Copy)]
enum TargetList {
    Sources,
    IncludeDirs,
    CompileDefs,
    CompileOpts,
    LinkLibs,
    LinkOpts,
}

// ---------------------------------------------------------------------------
// Public Entry Points (Tier 1 Native + Tier 2 Bridge)
// ---------------------------------------------------------------------------

/// Runs Kaon's native `CMakeLists.txt` frontend, lowering directly into `Interp`.
pub fn run_native(i: &mut Interp) -> Result<CmakeOutcome, String> {
    if std::env::var("KAON_CMAKE_BRIDGE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return Ok(CmakeOutcome::NeedsBridge("KAON_CMAKE_BRIDGE=1 requested".into()));
    }
    let root_file = join(&i.src, "CMakeLists.txt");
    let mut ev = CmakeEval::new(i);
    match ev.run_file(&root_file) {
        Ok(()) => {
            ev.lower_to_interp(i)?;
            if !is_agent_mode() {
                println!(
                    "CMakeLists.txt: {} ({} target{}, {} test{})",
                    paint("native fast-path", 2),
                    i.targets.len(),
                    if i.targets.len() == 1 { "" } else { "s" },
                    i.tests.len(),
                    if i.tests.len() == 1 { "" } else { "s" },
                );
            }
            Ok(CmakeOutcome::NativeOk)
        }
        Err(EvalErr::Bridge(reason)) => Ok(CmakeOutcome::NeedsBridge(reason)),
        Err(EvalErr::Fatal(msg)) => Err(msg),
    }
}

/// Zero-overhead `cmake -G Ninja` bridge with content-hash skip and KGRF v3 pre-warm.
pub fn run_bridge(state: &State, build: &str, i: &Interp, reason: &str) -> Result<(), String> {
    let start = std::time::Instant::now();
    let hash_path = format!("{build}/kaon-private/cmake_bridge.hash");
    let sig = compute_cmake_tree_hash(&state.src, &state.options);

    let ninja_exists = is_file(&join(build, "build.ninja"));
    let hash_matches = read(&hash_path).is_ok_and(|old| old.trim() == sig);

    if ninja_exists && hash_matches {
        if !is_agent_mode() {
            println!("CMake bridge: {} ({reason})", paint("up-to-date (content-hash skip)", 2));
        }
    } else {
        let cmake = which("cmake").ok_or_else(|| {
            format!("CMakeLists.txt needs the CMake bridge ({reason}), but `cmake` was not found in PATH")
        })?;
        if !is_agent_mode() {
            println!("CMake bridge: invoking `cmake -G Ninja` ({reason})");
        }

        let mut cmd = vec![
            cmake,
            "-S".into(),
            state.src.clone(),
            "-B".into(),
            build.to_string(),
            "-G".into(),
            "Ninja".into(),
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
        ];

        // Forward Kaon buildtype -> CMAKE_BUILD_TYPE
        let bt = match i.opts.text("buildtype").as_str() {
            "debug" => "Debug",
            "debugoptimized" => "RelWithDebInfo",
            "minsize" => "MinSizeRel",
            _ => "Release",
        };
        cmd.push(format!("-DCMAKE_BUILD_TYPE={bt}"));

        // Prefer shuriken if present, else ninja
        if let Some(sh) = which("shuriken").or_else(|| which("ninja")) {
            cmd.push(format!("-DCMAKE_MAKE_PROGRAM={sh}"));
        }

        // Forward Kaon compilers if already configured via native/cross files or env
        if let Some(cc) = i.binaries.get("c").and_then(|v| v.first()) {
            cmd.push(format!("-DCMAKE_C_COMPILER={cc}"));
        }
        if let Some(cxx) = i.binaries.get("cpp").and_then(|v| v.first()) {
            cmd.push(format!("-DCMAKE_CXX_COMPILER={cxx}"));
        }

        // Forward user options as -D<K>=<V> (skipping Kaon-internal options)
        for (k, v) in &state.options {
            if !matches!(k.as_str(), "buildtype" | "b_target" | "b_pgo" | "b_lto" | "b_sanitize") {
                cmd.push(format!("-D{k}={v}"));
            }
        }

        let out = run(&cmd, &state.src, &[], None)?;
        if !is_agent_mode() {
            if !out.out.is_empty() {
                print!("{}", out.out);
            }
            if !out.err.is_empty() {
                eprint!("{}", out.err);
            }
        }
        if out.code != 0 {
            return Err(format!("cmake -G Ninja failed with exit code {}", out.code));
        }
        write_if_changed(&hash_path, &format!("{sig}\n"))?;
    }

    write_if_changed(&format!("{build}/.gitignore"), "# Written by Kaon.\n*\n")?;
    state.save(build)?;

    // Pre-warm `.kaon_graph` (KGRF v3 binary graph snapshot) directly over `build.ninja`
    let _ = std::fs::remove_file(format!("{build}/.kaon_graph"));
    let _ = exec::load_graph(build);

    if is_agent_mode() {
        println!(
            "{}",
            json!({
                "kaon": "configure",
                "mode": "cmake-bridge",
                "reason": reason,
                "build": build,
                "elapsed_s": (start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            })
        );
    } else {
        println!(
            "CMake bridge ready in {:.2}s — run `kaon compile -C {build}` to build with internal Shuriken + KCAS.",
            start.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn compute_cmake_tree_hash(src: &str, opts: &BTreeMap<String, String>) -> String {
    let mut buf = String::new();
    for (k, v) in opts {
        buf.push_str(k);
        buf.push('=');
        buf.push_str(v);
        buf.push('\n');
    }
    let mut files = Vec::new();
    collect_cmake_files(src, 0, &mut files);
    files.sort();
    for f in files {
        buf.push_str(&f);
        buf.push('\0');
        if let Ok(content) = read(&f) {
            buf.push_str(&sha1(&content));
        }
        buf.push('\n');
    }
    sha1(&buf)
}

fn collect_cmake_files(dir: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || matches!(name.as_str(), "build" | "target" | "node_modules" | "work") {
            continue;
        }
        let path = slashes(&entry.path().to_string_lossy());
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                collect_cmake_files(&path, depth + 1, out);
            } else if ft.is_file() && (name == "CMakeLists.txt" || name.ends_with(".cmake")) {
                out.push(path);
            }
        }
    }
}

fn default_target_filename(name: &str, kind: Kind, win: bool, darwin: bool) -> String {
    let prefix = match kind {
        Kind::Executable => "",
        _ => "lib",
    };
    let suffix = match kind {
        Kind::Executable if win => "exe",
        Kind::Executable => "",
        Kind::Static => "a",
        _ if win => "dll",
        Kind::Shared if darwin => "dylib",
        _ => "so",
    };
    if suffix.is_empty() {
        format!("{prefix}{name}")
    } else {
        format!("{prefix}{name}.{suffix}")
    }
}

fn find_matching_brace(s: &str, open_end: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 1usize;
    let mut i = open_end;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn is_cmake_bool_const(s: &str) -> bool {
    let u = s.to_ascii_uppercase();
    matches!(
        u.as_str(),
        "1" | "0" | "ON" | "OFF" | "YES" | "NO" | "TRUE" | "FALSE" | "Y" | "N" | "IGNORE" | "NOTFOUND"
    ) || s.parse::<f64>().is_ok()
}

fn is_truthy(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let u = s.to_ascii_uppercase();
    if matches!(u.as_str(), "0" | "OFF" | "NO" | "FALSE" | "N" | "IGNORE" | "NOTFOUND")
        || u.ends_with("-NOTFOUND")
    {
        return false;
    }
    if let Ok(n) = s.parse::<f64>() {
        return n != 0.0;
    }
    true
}

fn parse_num(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(0.0)
}

fn cmp_version(a: &str, b: &str) -> std::cmp::Ordering {
    let pa: Vec<u64> = a.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let pb: Vec<u64> = b.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let len = pa.len().max(pb.len());
    for i in 0..len {
        let va = *pa.get(i).unwrap_or(&0);
        let vb = *pb.get(i).unwrap_or(&0);
        if va != vb {
            return va.cmp(&vb);
        }
    }
    std::cmp::Ordering::Equal
}

fn is_builtin_command(name: &str) -> bool {
    matches!(
        name,
        "cmake_minimum_required"
            | "cmake_policy"
            | "project"
            | "enable_language"
            | "set"
            | "unset"
            | "option"
            | "list"
            | "string"
            | "math"
            | "file"
            | "configure_file"
            | "include"
            | "add_subdirectory"
            | "add_executable"
            | "add_library"
            | "target_sources"
            | "target_include_directories"
            | "target_compile_definitions"
            | "target_compile_options"
            | "target_link_libraries"
            | "target_link_options"
            | "target_compile_features"
            | "include_directories"
            | "add_definitions"
            | "add_compile_definitions"
            | "add_compile_options"
            | "add_link_options"
            | "link_libraries"
            | "set_target_properties"
            | "set_property"
            | "get_target_property"
            | "find_package"
            | "find_program"
            | "enable_testing"
            | "add_test"
            | "message"
            | "install"
    )
}

fn query_pkg_config(pkg: &str) -> Option<(Vec<String>, Vec<String>)> {
    let pc = which("pkg-config")?;
    let chk = run(&[pc.clone(), "--exists".into(), pkg.into()], ".", &[], None).ok()?;
    if chk.code != 0 {
        return None;
    }
    let cflags_out = run(&[pc.clone(), "--cflags".into(), pkg.into()], ".", &[], None).ok()?;
    let libs_out = run(&[pc, "--libs".into(), pkg.into()], ".", &[], None).ok()?;
    let cflags = cflags_out.out.split_whitespace().map(String::from).collect();
    let libs = libs_out.out.split_whitespace().map(String::from).collect();
    Some((cflags, libs))
}

fn collect_glob(full_pat: &str, recurse: bool, out: &mut Vec<String>) {
    let dir = dirname(full_pat);
    let file_pat = basename(full_pat);
    let base = if dir.is_empty() { "." } else { dir };
    walk_glob(base, file_pat, recurse, out);
}

fn walk_glob(dir: &str, pat: &str, recurse: bool, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = slashes(&entry.path().to_string_lossy());
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                if recurse && !name.starts_with('.') {
                    walk_glob(&path, pat, true, out);
                }
            } else if ft.is_file() && glob_match(pat, &name) {
                out.push(normalize(&path));
            }
        }
    }
}

fn glob_match(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Zero-dependency regex matcher covering anchors (`^`, `$`), `.`, `*`, `+`, `?`, `|`, and escapes.
fn simple_regex_match(pat: &str, text: &str) -> bool {
    simple_regex_find(pat, text).is_some()
}

fn simple_regex_find(pat: &str, text: &str) -> Option<String> {
    for alt in pat.split('|') {
        let anchored_start = alt.starts_with('^');
        let anchored_end = alt.ends_with('$');
        let core = alt.strip_prefix('^').unwrap_or(alt);
        let core = core.strip_suffix('$').unwrap_or(core);
        let starts: Vec<usize> = if anchored_start {
            vec![0]
        } else {
            text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())).collect()
        };
        for s in starts {
            if let Some(end) = regex_match_here(core.as_bytes(), text.as_bytes(), s, anchored_end) {
                return Some(text[s..end].to_string());
            }
        }
    }
    None
}

fn simple_regex_replace(pat: &str, repl: &str, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(m) = simple_regex_find(pat, rest) {
            if m.is_empty() {
                let ch = rest.chars().next().unwrap();
                out.push(ch);
                rest = &rest[ch.len_utf8()..];
                continue;
            }
            if let Some(idx) = rest.find(&m) {
                out.push_str(&rest[..idx]);
                out.push_str(repl);
                rest = &rest[idx + m.len()..];
                continue;
            }
        }
        out.push_str(rest);
        break;
    }
    out
}

fn regex_match_here(pat: &[u8], text: &[u8], ti: usize, anchored_end: bool) -> Option<usize> {
    if pat.is_empty() {
        return (!anchored_end || ti == text.len()).then_some(ti);
    }
    let (atom, rest_start) = if pat[0] == b'\\' && pat.len() >= 2 {
        (pat[1], 2)
    } else {
        (pat[0], 1)
    };
    let is_dot = pat[0] == b'.';
    let quant = pat.get(rest_start).copied();
    let after = if matches!(quant, Some(b'*' | b'+' | b'?')) { rest_start + 1 } else { rest_start };

    let matches_byte = |b: u8| -> bool { is_dot || b == atom };

    match quant {
        Some(b'*') => {
            let mut max_end = ti;
            while max_end < text.len() && matches_byte(text[max_end]) {
                max_end += 1;
            }
            for k in (ti..=max_end).rev() {
                if let Some(e) = regex_match_here(&pat[after..], text, k, anchored_end) {
                    return Some(e);
                }
            }
            None
        }
        Some(b'+') => {
            if ti >= text.len() || !matches_byte(text[ti]) {
                return None;
            }
            let mut max_end = ti + 1;
            while max_end < text.len() && matches_byte(text[max_end]) {
                max_end += 1;
            }
            for k in (ti + 1..=max_end).rev() {
                if let Some(e) = regex_match_here(&pat[after..], text, k, anchored_end) {
                    return Some(e);
                }
            }
            None
        }
        Some(b'?') => {
            if ti < text.len() && matches_byte(text[ti]) {
                if let Some(e) = regex_match_here(&pat[after..], text, ti + 1, anchored_end) {
                    return Some(e);
                }
            }
            regex_match_here(&pat[after..], text, ti, anchored_end)
        }
        _ => {
            if ti < text.len() && matches_byte(text[ti]) {
                regex_match_here(&pat[after..], text, ti + 1, anchored_end)
            } else {
                None
            }
        }
    }
}

/// Recursive-descent integer expression evaluator for CMake `math(EXPR ...)`.
fn eval_math_expr(expr: &str) -> Result<i64, String> {
    let mut p = MathParser { bytes: expr.as_bytes(), i: 0 };
    let v = p.parse_bitor()?;
    p.skip_ws();
    if p.i != p.bytes.len() {
        return Err(format!("trailing characters in `{expr}`"));
    }
    Ok(v)
}

struct MathParser<'a> {
    bytes: &'a [u8],
    i: usize,
}

impl<'a> MathParser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.bytes.len() && self.bytes[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.i).copied()
    }
    fn parse_bitor(&mut self) -> Result<i64, String> {
        let mut v = self.parse_bitxor()?;
        while self.peek() == Some(b'|') {
            self.i += 1;
            v |= self.parse_bitxor()?;
        }
        Ok(v)
    }
    fn parse_bitxor(&mut self) -> Result<i64, String> {
        let mut v = self.parse_bitand()?;
        while self.peek() == Some(b'^') {
            self.i += 1;
            v ^= self.parse_bitand()?;
        }
        Ok(v)
    }
    fn parse_bitand(&mut self) -> Result<i64, String> {
        let mut v = self.parse_shift()?;
        while self.peek() == Some(b'&') {
            self.i += 1;
            v &= self.parse_shift()?;
        }
        Ok(v)
    }
    fn parse_shift(&mut self) -> Result<i64, String> {
        let mut v = self.parse_add()?;
        loop {
            self.skip_ws();
            if self.i + 1 < self.bytes.len() && &self.bytes[self.i..self.i + 2] == b"<<" {
                self.i += 2;
                v = v.wrapping_shl(self.parse_add()? as u32);
            } else if self.i + 1 < self.bytes.len() && &self.bytes[self.i..self.i + 2] == b">>" {
                self.i += 2;
                v = v.wrapping_shr(self.parse_add()? as u32);
            } else {
                break;
            }
        }
        Ok(v)
    }
    fn parse_add(&mut self) -> Result<i64, String> {
        let mut v = self.parse_mul()?;
        loop {
            match self.peek() {
                Some(b'+') => {
                    self.i += 1;
                    v = v.wrapping_add(self.parse_mul()?);
                }
                Some(b'-') => {
                    self.i += 1;
                    v = v.wrapping_sub(self.parse_mul()?);
                }
                _ => break,
            }
        }
        Ok(v)
    }
    fn parse_mul(&mut self) -> Result<i64, String> {
        let mut v = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(b'*') => {
                    self.i += 1;
                    v = v.wrapping_mul(self.parse_unary()?);
                }
                Some(b'/') => {
                    self.i += 1;
                    let d = self.parse_unary()?;
                    if d == 0 {
                        return Err("division by zero".into());
                    }
                    v /= d;
                }
                Some(b'%') => {
                    self.i += 1;
                    let d = self.parse_unary()?;
                    if d == 0 {
                        return Err("modulo by zero".into());
                    }
                    v %= d;
                }
                _ => break,
            }
        }
        Ok(v)
    }
    fn parse_unary(&mut self) -> Result<i64, String> {
        match self.peek() {
            Some(b'+') => {
                self.i += 1;
                self.parse_unary()
            }
            Some(b'-') => {
                self.i += 1;
                Ok(self.parse_unary()?.wrapping_neg())
            }
            Some(b'~') => {
                self.i += 1;
                Ok(!self.parse_unary()?)
            }
            Some(b'(') => {
                self.i += 1;
                let v = self.parse_bitor()?;
                if self.peek() != Some(b')') {
                    return Err("unclosed `(`".into());
                }
                self.i += 1;
                Ok(v)
            }
            _ => self.parse_number(),
        }
    }
    fn parse_number(&mut self) -> Result<i64, String> {
        self.skip_ws();
        let start = self.i;
        if self.i + 2 <= self.bytes.len()
            && self.bytes[self.i] == b'0'
            && matches!(self.bytes[self.i + 1], b'x' | b'X')
        {
            self.i += 2;
            let hex_start = self.i;
            while self.i < self.bytes.len() && self.bytes[self.i].is_ascii_hexdigit() {
                self.i += 1;
            }
            let s = std::str::from_utf8(&self.bytes[hex_start..self.i]).unwrap_or("");
            return i64::from_str_radix(s, 16).map_err(|e| e.to_string());
        }
        while self.i < self.bytes.len() && self.bytes[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i == start {
            return Err("expected number".into());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.i]).unwrap_or("");
        s.parse::<i64>().map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolchain::{Cache, Machine};

    fn test_interp(src: &str, build: &str) -> Interp {
        let m = Machine::build();
        Interp {
            opts: crate::options::Options::new(),
            src: src.into(),
            build: build.into(),
            to_src: src.into(),
            private: format!("{build}/kaon-private"),
            subdir: String::new(),
            subproject: String::new(),
            project_dir: String::new(),
            vars: HashMap::new(),
            compilers: BTreeMap::new(),
            native_compilers: BTreeMap::new(),
            native_binaries: HashMap::new(),
            rust: None,
            machine: Rc::new(m.clone()),
            build_machine: Rc::new(m),
            cross: false,
            binaries: HashMap::new(),
            properties: HashMap::new(),
            cache: Rc::new(Cache::load(&format!("{build}/kaon-private"))),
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
            verbose: false,
        }
    }

    #[test]
    fn lex_comments_brackets_and_quotes() {
        let src = r#"
# line comment
#[[ bracket
comment ]]
project(Demo VERSION 1.2.3 LANGUAGES C CXX)
set(MSG "hello \"world\"\n")
set(RAW [=[no ${expansion} here]=])
"#;
        let cmds = lex_cmake(src).unwrap();
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0].name, "project");
        assert_eq!(cmds[1].args[1].text, "hello \"world\"\n");
        assert!(cmds[2].args[1].bracket);
        assert_eq!(cmds[2].args[1].text, "no ${expansion} here");
    }

    #[test]
    fn eval_conditions_loops_functions_and_math() {
        let tmp = format!("{}/kaon_cmake_unit_1", slashes(&std::env::temp_dir().to_string_lossy()));
        let _ = std::fs::remove_dir_all(&tmp);
        mkdir(&tmp).unwrap();
        let i = test_interp(&tmp, &format!("{tmp}/build"));
        let mut ev = CmakeEval::new(&i);

        let script = r#"
project(Calc VERSION 2.4.1 LANGUAGES CXX)
set(ITEMS a b c)
set(ACC "")
foreach(X IN LISTS ITEMS)
  string(TOUPPER "${X}" XU)
  list(APPEND ACC "${XU}")
endforeach()
function(add_two OUT VAL)
  math(EXPR RES "${VAL} * 2 + (1 << 3)")
  set(${OUT} "${RES}" PARENT_SCOPE)
endfunction()
add_two(TOTAL 7)
if(TOTAL EQUAL 22 AND PROJECT_VERSION VERSION_GREATER "2.0.0")
  set(OK ON)
else()
  set(OK OFF)
endif()
"#;
        let cmds = lex_cmake(script).unwrap();
        let ast = parse_blocks(&cmds).unwrap();
        assert!(ev.exec_nodes(&ast).is_ok());
        assert_eq!(ev.get_var("ACC").as_deref(), Some("A;B;C"));
        assert_eq!(ev.get_var("TOTAL").as_deref(), Some("22"));
        assert_eq!(ev.get_var("OK").as_deref(), Some("ON"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn eval_generator_expressions() {
        let tmp = format!("{}/kaon_cmake_unit_2", slashes(&std::env::temp_dir().to_string_lossy()));
        let i = test_interp(&tmp, &format!("{tmp}/build"));
        let mut ev = CmakeEval::new(&i);
        ev.build_type = "Release".into();
        assert_eq!(
            ev.eval_genex("$<BUILD_INTERFACE:/inc/a>$<INSTALL_INTERFACE:include>", None),
            "/inc/a"
        );
        assert_eq!(ev.eval_genex("$<IF:$<CONFIG:Release>,-O3,-O0>", None), "-O3");
        assert_eq!(ev.eval_genex("$<IF:$<NOT:$<BOOL:OFF>>,YES,NO>", None), "YES");
    }

    #[test]
    fn configure_file_substitutions() {
        let tmp = format!("{}/kaon_cmake_unit_3", slashes(&std::env::temp_dir().to_string_lossy()));
        let i = test_interp(&tmp, &format!("{tmp}/build"));
        let mut ev = CmakeEval::new(&i);
        ev.set_var("APP_VER", "3.1.0".into());
        ev.set_var("HAVE_ZSTD", "ON".into());
        ev.set_var("HAVE_LZ4", "OFF".into());
        let tpl = "#define VER \"@APP_VER@\"\n#cmakedefine HAVE_ZSTD\n#cmakedefine HAVE_LZ4\n#cmakedefine01 HAVE_ZSTD\n";
        let out = ev.render_configure_file(tpl, true);
        assert!(out.contains("#define VER \"3.1.0\""));
        assert!(out.contains("#define HAVE_ZSTD"));
        assert!(out.contains("/* #undef HAVE_LZ4 */"));
        assert!(out.contains("#define HAVE_ZSTD 1"));
    }

    #[test]
    fn bridge_trigger_on_custom_command() {
        let tmp = format!("{}/kaon_cmake_unit_4", slashes(&std::env::temp_dir().to_string_lossy()));
        let i = test_interp(&tmp, &format!("{tmp}/build"));
        let mut ev = CmakeEval::new(&i);
        let cmds = lex_cmake("project(Big)\nadd_custom_command(OUTPUT foo.c COMMAND gen)").unwrap();
        let ast = parse_blocks(&cmds).unwrap();
        match ev.exec_nodes(&ast) {
            Err(EvalErr::Bridge(reason)) => assert!(reason.contains("add_custom_command")),
            _ => panic!("expected bridge fallback for add_custom_command"),
        }
    }
}
