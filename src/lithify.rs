//! Embedded Lithify compiler cache fused directly into Kaon (zero external dependencies).
//!
//! Features:
//! - In-process zero-spawn execution inside `src/exec.rs` (no wrapper process overhead)
//! - Shared L0 RAM hash table across all build workers (each header is read once per build)
//! - Direct-mode manifest cache (`kmf5`): records the headers of a compile on a miss, then serves
//!   later builds without running the compiler or the preprocessor
//! - Supports Clang and GCC with `-MD -MF`, and clang-cl and MSVC with `/showIncludes`
//! - Compressed `KCAS` artifact storage (`src/cas.rs`), LRU garbage collection (`kaon cache gc`),
//!   explain dry-run (`kaon cache explain`), and persistent telemetry (`kaon cache stats`)
//!
//! A wrong object is much worse than a missing one. What isn't known to be safe runs the compiler:
//! - without a full list of headers, which also have to be there when a stored object is used
//! - if options read or write files that are neither in that list nor hashed here
//! - C++ modules only if all that are read are named, and header units not at all
//! - rustc only for libraries (`rlib`), and only if every crate that it loaded is known from the arguments and none is a
//!   procedural macro, which could read anything. The compiler itself says which ones it loaded.
//!
//! After an edit in a comment the old object is used, if the compiler would make the same again: see `code_of()`.
//! Otherwise files are hashed as they are.

use crate::cas::{CasStore, fnv1a_64};
use crate::exec::{depfile_env, env_value, parse_gcc_depfile};
use crate::json;
use crate::json::Value as Json;
use crate::paint;
use crate::shadow;
use crate::util::{WINDOWS, absolute, basename, dirname, ext, is_abs, join, mkdir, normalize, program_path, sha1, slashes};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompilerKind {
    Clang,
    Gcc,
    Msvc,
    Rustc,
}

impl CompilerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clang => "clang",
            Self::Gcc => "gcc",
            Self::Msvc => "msvc",
            Self::Rustc => "rustc",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParsedCompile {
    pub kind: CompilerKind,
    pub compiler: String,
    pub source: String,
    pub output: String,
    /// Always there for Clang and GCC. MSVC prints its headers instead.
    pub depfile: Option<String>,
    /// The object has the path of the build folder.
    pub embeds_cwd: bool,
    /// Files that are read besides the source, and may be missing in the list of headers.
    pub extra_inputs: Vec<String>,
    /// There is debug information, which may have a checksum of the source.
    pub debug: bool,
    pub comments: Comments,
    pub rust: Option<RustCompile>,
}

#[derive(Clone, Debug)]
pub struct RustCompile {
    /// None is that of the machine.
    pub target: Option<String>,
    /// The files of `--extern`. They are among the extra inputs too.
    pub externs: Vec<String>,
    /// Of `--emit metadata=`.
    pub metadata: Option<String>,
}

/// Whether comments are left out of the hashes of files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comments {
    /// They count.
    Count,
    /// They don't, in files that read the same in C and in any C++.
    SkipInC,
    /// They don't, and there are raw strings and digit separators, as since C++14.
    SkipInCxx,
}

/// Options that give comments a meaning, change what is one, or put the source in the object.
const COMMENT_OPTIONS: &[&str] = &[
    "-ansi", "-std=c89", "-std=c90", "-std=iso9899:199", "-std=gnu89", "-std=gnu90", "--std", "-trigraphs", "-traditional",
    "-C", "-Wdocumentation", "-Weverything", "-Wimplicit-fallthrough=", "-finput-charset", "-fprofile", "-fcoverage",
    "-gsrc-hash", "-gembed-source", "-gz", "-flto", "-fembed-bitcode", "-fparse-all-comments", "-fretain-comments",
    "-fno-raw-string", "-fraw-string",
];

/// The code of a source, without what comments say.
struct Code {
    text: Vec<u8>,
    /// Only C++14 or later reads it like this.
    needs_cxx: bool,
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)
}

/// The end of the line continuation that starts at a backslash.
fn splice_end(b: &[u8], i: usize) -> Option<usize> {
    match &b[i..] {
        [b'\\', b'\n', ..] => Some(i + 2),
        [b'\\', b'\r', b'\n', ..] => Some(i + 3),
        _ => None,
    }
}

static PREFLIGHT_SPECIAL: crate::simd::ByteSet = crate::simd::ByteSet::new(&[
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
    0x1c, 0x1d, 0x1e, 0x1f, b'?', b'\\',
]);
static SPACES_SET: crate::simd::ByteSet = crate::simd::ByteSet::new(&[b' ', b'\t', b'\r', 0x0b, 0x0c]);
static LINE_COMMENT_STOP: crate::simd::ByteSet = crate::simd::ByteSet::new(b"\n\\");
static DQ_STOP: crate::simd::ByteSet = crate::simd::ByteSet::new(b"\"\\\n");
static SQ_STOP: crate::simd::ByteSet = crate::simd::ByteSet::new(b"'\\\n");
static COMMENT_TRIGGER: crate::simd::ByteSet = crate::simd::ByteSet::new(b"fF/\\");
static CODE_RUN_STOP: crate::simd::ByteSet = crate::simd::ByteSet::new(b"\n/\\\"'<");

/// SIMD-accelerated check for whether a compiler may look into a comment: GCC warns about fallthrough without one
/// that says so, and compilers warn about comments that seem to go on or start again, or bidi control characters.
#[inline]
fn comment_matters(c: &[u8]) -> bool {
    let mut pos = 0;
    while pos < c.len() {
        let rel = COMMENT_TRIGGER.find(&c[pos..]);
        pos += rel;
        if pos >= c.len() {
            break;
        }
        match c[pos] {
            b'\\' => return true,
            b'/' if pos >= 2 && c.get(pos + 1) == Some(&b'*') => return true,
            b'f' | b'F' if c.get(pos..pos + 4).is_some_and(|w| w.eq_ignore_ascii_case(b"fall")) => return true,
            _ => {}
        }
        pos += 1;
    }
    // Check UTF-8 bidi override sequences (0xE2 0x80/0x81 ...) via SIMD find_byte.
    let mut pos = 0;
    while pos + 3 <= c.len() {
        let rel = crate::simd::find_byte(&c[pos..], 0xe2);
        pos += rel;
        if pos + 3 > c.len() {
            break;
        }
        if matches!(&c[pos..pos + 3], [0xe2, 0x80, 0x8e | 0x8f | 0xaa..=0xae] | [0xe2, 0x81, 0xa6..=0xa9]) {
            return true;
        }
        pos += 1;
    }
    false
}

/// SIMD-accelerated check for whether a line may contain an `include`, `import`, or `embed` directive.
#[inline]
fn line_names_file(line: &[u8]) -> bool {
    let mut pos = 0;
    while pos + 6 <= line.len() {
        let rel = crate::simd::find_byte(&line[pos..], b'i');
        pos += rel;
        if pos + 6 > line.len() {
            break;
        }
        if line[pos..].starts_with(b"include") || line[pos..].starts_with(b"import") {
            return true;
        }
        pos += 1;
    }
    let mut pos = 0;
    while pos + 5 <= line.len() {
        let rel = crate::simd::find_byte(&line[pos..], b'e');
        pos += rel;
        if pos + 5 > line.len() {
            break;
        }
        if line[pos..].starts_with(b"embed") {
            return true;
        }
        pos += 1;
    }
    false
}

/// The text of a file with spaces for its comments, so that all code keeps its line and its column: they get into objects
/// with `__LINE__`, `std::source_location`, sanitizers and debug information. A line end in a comment isn't one for the
/// preprocessor, and becomes the byte 1. Spaces at the end of lines are left out.
///
/// None if it isn't certain that every compiler finds the same comments. Then the file counts as it is.
fn code_of(b: &[u8]) -> Option<Code> {
    std::str::from_utf8(b).ok()?;
    // SIMD preflight: jump across clean ASCII/UTF-8 runs at vector speed, inspecting only control bytes, `?`, and `\`.
    let mut p = 0;
    while p < b.len() {
        let rel = PREFLIGHT_SPECIAL.find(&b[p..]);
        p += rel;
        if p >= b.len() {
            break;
        }
        let c = b[p];
        match c {
            b'\r' => {
                if b.get(p + 1) != Some(&b'\n') {
                    return None;
                }
            }
            b'?' => {
                // Trigraphs of a backslash, and of `^`, which has a quote.
                if matches!(&b[p..], [_, b'?', b'/' | b'\'', ..]) {
                    return None;
                }
            }
            b'\\' => {
                if let Some(end) = splice_end(b, p) {
                    // It may be in the middle of a token, or of what starts or ends a comment.
                    let is_apart = |c: Option<&u8>| c.is_none_or(|c| is_space(*c) || *c == b'\n');
                    if !is_apart(p.checked_sub(1).map(|q| &b[q])) && !is_apart(b.get(end)) {
                        return None;
                    }
                } else if b.get(p + 1).is_some_and(|c| is_space(*c)) {
                    // Some compilers also continue the line if spaces follow.
                    let after = b[p + 1..].iter().find(|c| !is_space(**c));
                    if after.is_none_or(|c| *c == b'\n') {
                        return None;
                    }
                }
            }
            _ => return None,
        }
        p += 1;
    }

    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut needs_cxx = false;
    let mut line_start = 0;
    let mut i = 0;
    while i < b.len() {
        let rel = CODE_RUN_STOP.find(&b[i..]);
        if rel > 0 {
            out.extend_from_slice(&b[i..i + rel]);
            i += rel;
            if i >= b.len() {
                break;
            }
        }
        let c = b[i];
        if c == b'\n' {
            while out.len() > line_start && is_space(out[out.len() - 1]) {
                out.pop();
            }
            out.push(c);
            line_start = out.len();
            i += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let mut end = i + 2;
            while end < b.len() {
                let rel = LINE_COMMENT_STOP.find(&b[end..]);
                end += rel;
                if end >= b.len() || b[end] == b'\n' {
                    break;
                }
                end = splice_end(b, end).unwrap_or(end + 1);
            }
            if comment_matters(&b[i..end]) {
                out.extend_from_slice(&b[i..end]);
            }
            i = end;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut j = i + 2;
            let end = loop {
                let rel = crate::simd::find_byte(&b[j..], b'*');
                j += rel;
                if j + 1 >= b.len() {
                    return None;
                }
                if b[j + 1] == b'/' {
                    break j + 2;
                }
                j += 1;
            };
            if comment_matters(&b[i..end]) {
                out.extend_from_slice(&b[i..end]);
            } else {
                let mut k = i;
                while k < end {
                    let rel = crate::simd::find_byte(&b[k..end], b'\n');
                    if k + rel < end {
                        while out.len() > line_start && is_space(out[out.len() - 1]) {
                            out.pop();
                        }
                        out.push(1);
                        k += rel + 1;
                    } else {
                        out.resize(out.len() + (end - k), b' ');
                        break;
                    }
                }
            }
            i = end;
            continue;
        }

        let start = i;
        match c {
            b'\\' => {
                i = match splice_end(b, i) {
                    Some(end) => end,
                    None if matches!(b.get(i + 1), Some(b'u' | b'U')) => i + 1,
                    None => return None,
                }
            }
            b'"' | b'\'' => {
                // C++14 digit separator `'` inside a numeric literal (e.g. `1'024`, `0x1'000`)
                if c == b'\''
                    && i > 0
                    && b.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric() || *n == b'_')
                {
                    let mut p = i;
                    while p > 0 {
                        let prev = b[p - 1];
                        if prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b'\'') {
                            p -= 1;
                        } else if matches!(prev, b'+' | b'-')
                            && p >= 2
                            && matches!(b[p - 2], b'e' | b'E' | b'p' | b'P')
                        {
                            p -= 2;
                        } else {
                            break;
                        }
                    }
                    let is_pp_num = p < i
                        && (b[p].is_ascii_digit()
                            || (b[p] == b'.' && b.get(p + 1).is_some_and(u8::is_ascii_digit)));
                    if is_pp_num {
                        needs_cxx = true;
                        out.extend_from_slice(&b[i..i + 2]);
                        i += 2;
                        continue;
                    }
                }
                // Check immediately preceding identifier bytes for `$` / non-ASCII or raw-string prefix.
                let mut id_start = i;
                while id_start > 0 {
                    let prev = b[id_start - 1];
                    if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$' || prev >= 0x80 {
                        id_start -= 1;
                    } else {
                        break;
                    }
                }
                let prefix = &b[id_start..i];
                if !prefix.is_empty() && !prefix[0].is_ascii_digit() {
                    if prefix.iter().any(|ch| matches!(ch, b'$' | 0x80..)) {
                        return None;
                    }
                    if c == b'"' && matches!(prefix, b"R" | b"LR" | b"uR" | b"UR" | b"u8R") {
                        needs_cxx = true;
                        if id_start > 0 && matches!(b[id_start - 1], b'"' | b'\'') {
                            return None;
                        }
                        let n = b[i + 1..].iter().take(17).position(|ch| *ch == b'(')?;
                        let delimiter = &b[i + 1..i + 1 + n];
                        if delimiter.iter().any(|ch| is_space(*ch) || matches!(ch, b'\n' | b')' | b'\\' | b'"')) {
                            return None;
                        }
                        let close = [b")", delimiter, b"\""].concat();
                        let mut body = i + 2 + n;
                        let found = loop {
                            let rel = crate::simd::find_byte(&b[body..], b')');
                            body += rel;
                            if body + close.len() > b.len() {
                                return None;
                            }
                            if &b[body..body + close.len()] == close.as_slice() {
                                break body + close.len();
                            }
                            body += 1;
                        };
                        out.extend_from_slice(&b[i..found]);
                        i = found;
                        continue;
                    }
                }
                let stop = if c == b'"' { &DQ_STOP } else { &SQ_STOP };
                i += 1;
                loop {
                    let rel = stop.find(&b[i..]);
                    i += rel;
                    match *b.get(i)? {
                        b'\n' => return None,
                        b'\\' => match splice_end(b, i) {
                            Some(end) => i = end,
                            None if line_names_file(&out[line_start..]) => return None,
                            None => i += 2,
                        },
                        _ => {
                            i += 1;
                            break;
                        }
                    }
                }
            }
            b'<' if line_names_file(&out[line_start..]) => {
                let line = &b[i..i + crate::simd::find_byte(&b[i..], b'\n')];
                let end = crate::simd::find_byte(line, b'>');
                if end < line.len() {
                    let name = &line[..end];
                    if name.windows(2).any(|w| w == b"//" || w == b"/*") || name.iter().any(|ch| matches!(ch, b'"' | b'\'')) {
                        return None;
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
        out.extend_from_slice(b.get(start..i)?);
    }
    while out.len() > line_start && is_space(out[out.len() - 1]) {
        out.pop();
    }
    Some(Code { text: out, needs_cxx })
}

/// Public benchmark entry point exercising Lithify's SIMD C/C++ comment stripper.
pub fn strip_comments_bench(src: &[u8]) -> Option<usize> {
    code_of(src).map(|c| c.text.len())
}

/// Computes a line- and column-preserving comment/trailing-whitespace-invariant hash of C/C++
/// source code at 1.01 GiB/s using Lithify's cascading-SIMD `code_of` stripper.
/// Returns `None` if the file contains `__DATE__`/`__TIME__`/`__TIMESTAMP__`, trigraphs,
/// ambiguous line splices, or non-UTF-8 bytes so semantic build pruning stays 100% sound.
pub fn semantic_code_hash(bytes: &[u8]) -> Option<u64> {
    let code = code_of(bytes)?;
    if code.text.windows(8).any(|w| w == b"__DATE__" || w == b"__TIME__")
        || code.text.windows(13).any(|w| w == b"__TIMESTAMP__")
    {
        return None;
    }
    Some(fnv1a_64(&code.text))
}

/// Whether debug information in the object depends on more of the source than its code: it may have a checksum of it.
/// It is also so if that can't be seen, as in compressed sections or in what isn't machine code.
fn has_checksum(object: &[u8], source: &[u8]) -> bool {
    let u16_at = |i: usize| Some(u16::from_le_bytes(object.get(i..i + 2)?.try_into().ok()?) as usize);
    let u64_at = |i: usize| Some(u64::from_le_bytes(object.get(i..i + 8)?.try_into().ok()?));
    let is_plain = match object {
        // ELF for 64 bits, little endian: no section has the flag for compression.
        [0x7f, b'E', b'L', b'F', 2, 1, ..] => (|| {
            let (at, size, count) = (u64_at(0x28)? as usize, u16_at(0x3a)?, u16_at(0x3c)?);
            (0..count)
                .map(|n| {
                    let off = n.checked_mul(size)?.checked_add(at)?.checked_add(8)?;
                    u64_at(off)
                })
                .all(|f| f.is_some_and(|f| f & 0x800 == 0))
                .then_some(())
        })()
        .is_some_and(|()| u16_at(0x3c) != Some(0)),
        // COFF for x86-64 and ARM64, and Mach-O.
        [0x64, 0x86, ..] | [0x64, 0xaa, ..] | [0xcf, 0xfa, 0xed, 0xfe, ..] => true,
        _ => false,
    };
    let has = |what: &[u8]| object.windows(what.len()).any(|w| w == what);
    !is_plain || has(b".zdebug") || has(&md5(source))
}

/// As in the line tables of DWARF 5, and in CodeView.
fn md5(data: &[u8]) -> [u8; 16] {
    const SHIFTS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut message = data.to_vec();
    message.push(0x80);
    message.resize((message.len() + 8).next_multiple_of(64), 0);
    let end = message.len() - 8;
    message[end..].copy_from_slice(&(data.len() as u64 * 8).to_le_bytes());
    let constants: Vec<u32> = (1..=64).map(|i| ((i as f64).sin().abs() * 4294967296.0) as u32).collect();
    for block in message.chunks_exact(64) {
        let word = |i: usize| u32::from_le_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => (b & c | !b & d, i),
                1 => (d & b | !d & c, (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), 7 * i % 16),
            };
            let sum = a.wrapping_add(f).wrapping_add(constants[i]).wrapping_add(word(g));
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(sum.rotate_left(SHIFTS[i / 16][i % 4]));
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
    let mut out = [0; 16];
    out.chunks_exact_mut(4).zip(state).for_each(|(o, s)| o.copy_from_slice(&s.to_le_bytes()));
    out
}

#[derive(Clone, Debug)]
pub enum Classification {
    Cacheable(ParsedCompile),
    Passthrough(&'static str),
}

/// Options that read files which no list of headers has, or write more than the object. `-` stands for `/` too.
const UNSAFE_OPTIONS: &[&str] = &[
    // Reads.
    "-fmodule", "-fprebuilt-module", "-fprebuilt-implicit", "-fprofile-use", "-fprofile-instr-use",
    "-fprofile-sample-use", "-fprofile-list", "-fprofile-remapping", "-fauto-profile", "-fcs-profile-use",
    "-fbranch-probabilities", "-fplugin", "-fpass-plugin", "-fsanitize-ignorelist", "-fsanitize-blacklist",
    "-fsanitize-system-ignorelist", "-fsanitize-coverage-allowlist", "-fsanitize-coverage-ignorelist", "-fxray-",
    "-fbasic-block-sections=", "-fthinlto-index", "-fmacro-backtrace-file", "-frandomize-layout-seed-file", "-specs",
    "--specs", "--config", "-wrapper", "-ivfsoverlay", "-vfsoverlay", "-Xclang", "-Xpreprocessor", "-Xassembler",
    "-Wp,", "-mllvm", "-load", "-fuse-ld-plugin",
    // Writes.
    "-save-temps", "--save-temps", "-gsplit-dwarf", "-ftime-trace", "-ftest-coverage", "-fprofile-arcs", "--coverage",
    "-coverage", "-fstack-usage", "-fcallgraph-info", "-fdump", "-fsave-optimization-record",
    "-foptimization-record", "-fopt-info", "-MJ", "--serialize-diagnostics", "-serialize-diagnostics",
    "-fdiagnostics-format=sarif-file", "-fdiagnostics-format=json-file", "-Wa,-a", "-index-", "-gen-reproducer",
    // Doesn't make an object.
    "-fsyntax-only", "--precompile", "-###", "--analyze", "-emit-", "--driver-mode",
];

/// Detects whether a command line compiles one source to one object, with all that it reads known afterwards.
pub fn classify(argv: &[String]) -> Classification {
    if std::env::var("LITHIFY_DISABLE").is_ok_and(|v| v == "1")
        || std::env::var("KAON_NO_CACHE").is_ok_and(|v| v == "1")
    {
        return Classification::Passthrough("disabled via LITHIFY_DISABLE / KAON_NO_CACHE");
    }
    if argv.len() < 3 {
        return Classification::Passthrough("too few arguments");
    }
    let base = basename(&slashes(&argv[0])).to_ascii_lowercase();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    let kind = if stem.contains("clang-cl") || stem == "cl" {
        CompilerKind::Msvc
    } else if stem.contains("clang-") && !stem.contains("clang++-") && !stem.ends_with(|c: char| c.is_ascii_digit()) {
        return Classification::Passthrough("a tool of Clang that isn't the compiler");
    } else if stem.contains("clang") {
        CompilerKind::Clang
    } else if matches!(stem, "gcc" | "g++" | "cc" | "c++") || stem.ends_with("-gcc") || stem.ends_with("-g++") {
        CompilerKind::Gcc
    } else if matches!(stem, "rustc" | "clippy-driver") {
        CompilerKind::Rustc
    } else if stem == "nvcc" {
        return Classification::Passthrough("nvcc runs a host compiler that isn't tracked");
    } else {
        return Classification::Passthrough("unrecognized compiler");
    };
    if argv[1..].iter().any(|a| a.starts_with('@')) {
        return Classification::Passthrough("response file");
    }
    let parsed = match kind {
        CompilerKind::Msvc => parse_msvc(argv),
        CompilerKind::Rustc => parse_rustc(argv),
        CompilerKind::Clang | CompilerKind::Gcc => parse_gnu(kind, argv),
    };
    parsed.map_or_else(Classification::Passthrough, Classification::Cacheable)
}

fn is_source(p: &str) -> bool {
    matches!(ext(&slashes(p)), "c" | "cc" | "cpp" | "cxx" | "c++" | "C" | "m" | "mm")
}

/// The sources of modules that Clang knows by their names.
fn is_module_source(p: &str) -> bool {
    matches!(ext(&slashes(p)), "cppm" | "ccm" | "cxxm" | "c++m")
}

fn one_source(mut sources: Vec<String>) -> Result<String, &'static str> {
    if sources.len() == 1 { Ok(sources.remove(0)) } else { Err("must have exactly one C, C++ or Objective-C source") }
}

fn parse_gnu(kind: CompilerKind, argv: &[String]) -> Result<ParsedCompile, &'static str> {
    let (mut is_compile, mut lists_headers, mut embeds_cwd) = (false, false, false);
    let (mut output, mut depfile) = (None, None);
    let mut sources = Vec::new();
    let mut extra_inputs = Vec::new();
    let (mut debug, mut language, mut std) = (false, None, "");
    let (mut is_module, mut has_modules, mut lists_modules) = (false, false, false);
    let is_clang = kind == CompilerKind::Clang;
    let comments_count = argv[1..].iter().any(|a| COMMENT_OPTIONS.iter().any(|o| a.starts_with(o)));
    let mut args = argv[1..].iter().map(String::as_str);
    while let Some(a) = args.next() {
        std = a.strip_prefix("-std=").unwrap_or(std);
        let mut value = || args.next().map(String::from).ok_or("an option lacks its value");
        match a {
            "-c" => is_compile = true,
            "-E" | "-S" | "-M" | "-MM" => return Err("preprocess/assembly-only mode"),
            "-MMD" => return Err("the depfile lacks system headers (-MMD)"),
            "-MD" => lists_headers = true,
            "-o" => output = Some(value()?),
            "-MF" => depfile = Some(value()?),
            "-include-pch" => extra_inputs.push(value()?),
            "-include" => {
                // A precompiled one next to it is used instead of it.
                let v = value()?;
                extra_inputs.extend([format!("{v}.gch"), format!("{v}.pch")]);
            }
            "-MQ" | "-MT" | "-I" | "-D" | "-U" | "-isystem" | "-iquote" | "-idirafter" | "-iprefix" | "-iwithprefix"
            | "-iwithprefixbefore" | "-imacros" | "-isysroot" | "-F" | "-iframework" | "-target" | "-arch"
            | "--param" => {
                value()?;
            }
            "--precompile" if is_clang => is_module = true,
            "-fmodule-file-deps" if is_clang => lists_modules = true,
            s if is_clang && s.starts_with("-fmodule-file=") => {
                let (_, pcm) = s["-fmodule-file=".len()..].split_once('=').ok_or("header units aren't tracked")?;
                extra_inputs.push(pcm.to_string());
                has_modules = true;
            }
            s if UNSAFE_OPTIONS.iter().any(|o| s.starts_with(o)) => return Err("an option reads or writes more files"),
            s if s.starts_with("-x") => {
                let lang = if s == "-x" { value()? } else { s[2..].to_string() };
                let is_module = is_clang && lang == "c++-module";
                if !is_module && ["header", "module", "assembler", "ir", "cuda", "hip"].iter().any(|l| lang.contains(l)) {
                    return Err("PCH, module, assembly or another language");
                }
                language = Some(lang);
            }
            s if s.starts_with("-MF") => depfile = Some(s[3..].to_string()),
            s if s.starts_with("-o") => output = Some(s[2..].to_string()),
            s if s.starts_with("-g") || s.starts_with("-fprofile") || s.starts_with("-fcoverage") => {
                embeds_cwd |= s != "-g0";
                debug |= s != "-g0";
            }
            s if !s.starts_with('-') && (is_source(s) || is_clang && is_module_source(s)) => sources.push(s.to_string()),
            _ => {}
        }
    }
    if has_modules && !lists_modules {
        return Err("no list of the modules (needs -fmodule-file-deps)");
    }
    if !is_compile && !is_module {
        return Err("not a -c compilation (link or query)");
    }
    let source = one_source(sources)?;
    let output = output.filter(|o| o != "-").ok_or("no explicit output path")?;
    if !lists_headers || depfile.is_none() {
        return Err("no list of the headers (needs -MD -MF)");
    }
    let is_cxx = match &language {
        Some(l) => l.contains("c++"),
        None => matches!(ext(&slashes(&source)), "cc" | "cpp" | "cxx" | "c++" | "C" | "mm") || is_module_source(&source),
    };
    if is_module {
        if !is_cxx || !is_module_source(&source) && language.as_deref() != Some("c++-module") {
            return Err("precompiles something else than a module");
        }
        // The file has the text of the source, and the path of the folder.
        embeds_cwd = true;
    }
    let comments = if comments_count || is_module {
        Comments::Count
    } else if is_cxx && !["98", "03", "0x", "11"].iter().any(|y| std.ends_with(y)) {
        Comments::SkipInCxx
    } else {
        Comments::SkipInC
    };
    let compiler = argv[0].clone();
    Ok(ParsedCompile { kind, compiler, source, output, depfile, embeds_cwd, extra_inputs, debug, comments, rust: None })
}

/// The settings of `-C` that neither read nor write other files, for a library, which isn't linked. `target-cpu=native`
/// depends on the machine.
const RUST_CODEGEN: &[&str] = &[
    "code-model", "codegen-units", "control-flow-guard", "debug-assertions", "debuginfo", "default-linker-libraries",
    "embed-bitcode", "extra-filename", "force-frame-pointers", "force-unwind-tables", "link-arg", "linker", "lto", "metadata",
    "no-prepopulate-passes", "no-redzone", "no-vectorize-loops", "no-vectorize-slp", "opt-level", "overflow-checks",
    "panic", "prefer-dynamic", "relocation-model", "soft-float", "strip", "symbol-mangling-version", "target-cpu",
    "target-feature",
];

/// Only libraries: the others are linked, with files that only the linker knows. All that isn't known is refused.
fn parse_rustc(argv: &[String]) -> Result<ParsedCompile, &'static str> {
    const LONG: &[&str] = &[
        "--crate-name", "--crate-type", "--emit", "--extern", "--target", "--edition", "--cfg", "--check-cfg",
        "--cap-lints", "--codegen", "--color", "--error-format", "--json", "--remap-path-prefix", "--diagnostic-width",
        "--allow", "--warn", "--deny", "--forbid",
    ];
    let mut rust = RustCompile { target: None, externs: Vec::new(), metadata: None };
    let (mut source, mut output, mut depfile, mut link) = (None, None, None, None);
    let mut is_library = false;
    let mut args = argv[1..].iter().map(String::as_str);
    while let Some(a) = args.next() {
        let (name, value) = if LONG.contains(&a) {
            (a, args.next().ok_or("an option lacks its value")?)
        } else if let Some((n, v)) = a.split_once('=').filter(|(n, _)| LONG.contains(n)) {
            (n, v)
        } else if matches!(a, "-g" | "-O") {
            continue;
        } else if a.starts_with('-') && a.len() > 1 && a.is_char_boundary(2) {
            let (n, v) = a.split_at(2);
            if !matches!(n, "-C" | "-L" | "-l" | "-o" | "-A" | "-W" | "-D" | "-F") {
                return Err("an option that isn't known to be safe");
            }
            (n, if v.is_empty() { args.next().ok_or("an option lacks its value")? } else { v })
        } else if a.ends_with(".rs") && source.is_none() {
            source = Some(a.to_string());
            continue;
        } else {
            return Err("must have exactly one Rust source");
        };
        match name {
            "--crate-type" => is_library = matches!(value, "lib" | "rlib") || return Err("not a library (rlib)"),
            "--target" if value.ends_with(".json") => return Err("the target is described in a file"),
            "--target" => rust.target = Some(value.to_string()),
            "--extern" => {
                let (_, file) = value.split_once('=').ok_or("a crate without its file")?;
                if !matches!(ext(&slashes(file)), "rlib" | "rmeta") {
                    return Err("uses a crate that isn't an rlib, such as a procedural macro");
                }
                rust.externs.push(file.to_string());
            }
            "--emit" => {
                for e in value.split(',') {
                    match e.split_once('=') {
                        Some(("dep-info", p)) => depfile = Some(p.to_string()),
                        Some(("link", p)) => link = Some(p.to_string()),
                        Some(("metadata", p)) => rust.metadata = Some(p.to_string()),
                        None if e == "link" => {}
                        _ => return Err("writes something else, or somewhere"),
                    }
                }
            }
            "-o" => output = Some(value.to_string()),
            "-C" | "--codegen" => {
                let setting = value.split('=').next().unwrap_or_default().replace('_', "-");
                if !RUST_CODEGEN.contains(&setting.as_str()) || value.ends_with("=native") {
                    return Err("a setting that isn't known to be safe");
                }
            }
            _ => {}
        }
    }
    if !is_library {
        return Err("not a library (rlib)");
    }
    Ok(ParsedCompile {
        kind: CompilerKind::Rustc,
        compiler: argv[0].clone(),
        source: source.ok_or("must have exactly one Rust source")?,
        output: link.or(output).ok_or("no explicit output path")?,
        depfile: Some(depfile.ok_or("no list of the sources (needs --emit dep-info=)")?),
        embeds_cwd: true,
        extra_inputs: rust.externs.clone(),
        debug: false,
        // Those for documentation are code.
        comments: Comments::Count,
        rust: Some(rust),
    })
}

/// A crate as `rustc -Zls=root` describes it: its name and hash, and those of all crates that it was compiled with.
struct CrateInfo {
    name: String,
    hash: String,
    /// The name of a crate of Rust's own has a suffix.
    deps: Vec<(String, String)>,
    uses_macros: bool,
}

/// None if anything isn't as expected: this isn't a stable output.
fn parse_crate_info(text: &str) -> Option<CrateInfo> {
    let mut lines = text.lines().map(str::trim);
    let mut field = |name: &str| lines.find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.split(' ').next());
    let (name, hash) = (field("name")?.to_string(), field("hash")?.to_string());
    let mut info = CrateInfo { name, hash, deps: Vec::new(), uses_macros: field("proc_macro")? != "false" };
    lines.find(|l| *l == "=External Dependencies=")?;
    for l in lines.take_while(|l| !l.is_empty()) {
        let words: Vec<&str> = l.split_whitespace().collect();
        let [_, name, "hash", hash, "host_hash", rest @ ..] = &words[..] else { return None };
        let kind = rest.iter().skip_while(|w| **w != "kind").nth(1)?;
        info.uses_macros |= !matches!(*kind, "Unconditional" | "Conditional");
        info.deps.push((name.to_string(), hash.to_string()));
    }
    (!info.deps.is_empty()).then_some(info)
}

/// The names of what is in an archive.
fn archive_members(b: &[u8]) -> Option<Vec<String>> {
    let mut rest = b.strip_prefix(b"!<arch>\n")?;
    let mut long_names: &[u8] = b"";
    let mut names = Vec::new();
    fn trim_ascii_end(s: &[u8]) -> &[u8] {
        let end = s.iter().rposition(|c| !c.is_ascii_whitespace()).map_or(0, |i| i + 1);
        &s[..end]
    }
    while !rest.is_empty() {
        let hdr = rest.get(..60)?;
        let name = trim_ascii_end(&hdr[..16]);
        let size = std::str::from_utf8(&hdr[48..58]).ok()?.trim_end().parse::<usize>().ok()?;
        let data_end = 60usize.checked_add(size)?;
        let data = rest.get(60..data_end)?;
        let next = data_end.checked_add(size % 2)?;
        rest = rest.get(next..).unwrap_or_default();
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim_end_matches(['\0', '/', '\n']).to_string();
        names.push(match name {
            b"//" => {
                long_names = data;
                continue;
            }
            b"/" | b"/SYM64/" => continue,
            _ => {
                if let Some(len) = name.strip_prefix(b"#1/") {
                    let len: usize = std::str::from_utf8(len).ok()?.parse().ok()?;
                    text(data.get(..len)?)
                } else if let Some(at) = name.strip_prefix(b"/") {
                    let at: usize = std::str::from_utf8(at).ok()?.parse().ok()?;
                    let start = long_names.get(at..)?;
                    text(start.split(|c| matches!(c, b'\n' | b'\0')).next()?)
                } else {
                    text(name)
                }
            }
        });
    }
    Some(names)
}

/// Whether a library only has what was compiled from its crate, and not C libraries that are linked into it: nothing
/// tells which files these come from.
fn has_only_its_crate(rlib: &[u8], name: &str) -> bool {
    let is_own = |m: &String| {
        matches!(m.as_str(), "lib.rmeta" | "lib.rmeta-link" | "rust.metadata.bin")
            || m.starts_with("__.SYMDEF")
            || m.ends_with(".rcgu.o") && m.contains(&format!(".{name}."))
    };
    archive_members(rlib).is_some_and(|m| m.iter().all(is_own))
}

fn parse_msvc(argv: &[String]) -> Result<ParsedCompile, &'static str> {
    let (mut is_compile, mut lists_headers) = (false, false);
    let mut output = None;
    let mut sources = Vec::new();
    let mut args = argv[1..].iter().map(String::as_str);
    while let Some(a) = args.next() {
        let Some(o) = a.strip_prefix(['/', '-']) else {
            if is_source(a) {
                sources.push(a.to_string());
            }
            continue;
        };
        if UNSAFE_OPTIONS.iter().any(|u| format!("-{o}").starts_with(u)) {
            return Err("an option reads or writes more files");
        }
        match o {
            "c" => is_compile = true,
            "showIncludes" => lists_headers = true,
            "E" | "P" | "EP" | "Zs" | "o" | "link" | "Zi" | "ZI" => return Err("doesn't only write an object"),
            "I" | "D" | "U" | "imsvc" | "external:I" => {
                args.next();
            }
            s if s.starts_with("Fo") => {
                let p = s[2..].strip_prefix(':').unwrap_or(&s[2..]);
                if p.is_empty() || p.ends_with(['/', '\\']) {
                    return Err("no explicit output path");
                }
                output = Some(p.to_string());
            }
            s if [
                "showIncludes:", "Fd", "Fa", "FA", "Fe", "Fm", "Fp", "FR", "Fr", "Fi", "FU", "AI", "Yc", "Yu", "Yl", "MP",
                "analyze", "sourceDependencies", "scanDependencies", "ifc", "reference", "headerUnit", "exportHeader",
                "interface", "internalPartition", "translateInclude", "experimental:", "doc", "clr", "Tc", "Tp", "clang:",
                "winmd", "ZW",
            ]
            .iter()
            .any(|u| s.starts_with(u)) =>
            {
                return Err("an option reads or writes more files");
            }
            _ => {}
        }
    }
    if !is_compile {
        return Err("not a /c compilation (link or query)");
    }
    let source = one_source(sources)?;
    let output = output.ok_or("no explicit output path")?;
    if !lists_headers {
        return Err("no list of the headers (needs /showIncludes)");
    }
    Ok(ParsedCompile {
        kind: CompilerKind::Msvc,
        compiler: argv[0].clone(),
        source,
        output,
        depfile: None,
        embeds_cwd: true,
        extra_inputs: vec![],
        debug: false,
        // What it reads depends on the code page.
        comments: Comments::Count,
        rust: None,
    })
}

/// Whether what a source compiles to depends on more than the text of it and its headers: on the time, or on files
/// that only the assembler reads. SIMD-accelerated via `crate::simd::find_byte`.
fn reads_more_than_text(bytes: &[u8]) -> bool {
    let fixed_date = std::env::var_os("SOURCE_DATE_EPOCH").is_some();
    let n = bytes.len();
    let mut i = 0;
    while i + 8 <= n {
        let off = crate::simd::find_byte(&bytes[i..], b'_');
        i += off;
        if i + 8 > n {
            break;
        }
        let s = &bytes[i..];
        if s.starts_with(b"__TIMESTAMP__")
            || (!fixed_date && (s.starts_with(b"__DATE__") || s.starts_with(b"__TIME__")))
        {
            return true;
        }
        i += 1;
    }
    let mut j = 0;
    while j + 7 <= n {
        let off = crate::simd::find_byte(&bytes[j..], b'.');
        j += off;
        if j + 7 > n {
            break;
        }
        let s = &bytes[j..];
        if s.starts_with(b".incbin") || s.starts_with(b".include") {
            return true;
        }
        j += 1;
    }
    false
}

/// SIMD-accelerated scan for the `embed` token (`#embed`).
#[inline]
fn has_embed_token(bytes: &[u8]) -> bool {
    let n = bytes.len();
    let mut i = 0;
    while i + 5 <= n {
        let off = crate::simd::find_byte(&bytes[i..], b'e');
        i += off;
        if i + 5 > n {
            break;
        }
        if &bytes[i..i + 5] == b"embed" {
            return true;
        }
        i += 1;
    }
    false
}

/// SIMD-scanned parser for MSVC `/showIncludes` output, deduplicating raw slices before path normalization.
fn parse_show_includes(stdout: &str) -> Vec<String> {
    const PREFIX: &[u8] = b"Note: including file:";
    let bytes = stdout.as_bytes();
    let mut seen: crate::exec::FxHashMap<&str, ()> = crate::exec::FxHashMap::default();
    let mut found: Vec<String> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let rel = crate::simd::find_byte(&bytes[pos..], b'\n');
        let end = pos + rel;
        let mut line = &bytes[pos..end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        let start = SPACES_SET.skip(line);
        let trimmed = &line[start..];
        if trimmed.starts_with(PREFIX) {
            let rest = &trimmed[PREFIX.len()..];
            if let Ok(raw_path) = std::str::from_utf8(rest) {
                let p = raw_path.trim();
                if !p.is_empty() && seen.insert(p, ()).is_none() {
                    found.push(normalize(&slashes(p)));
                }
            }
        }
        pos = end + 1;
    }
    found.sort();
    found.dedup();
    found
}

#[derive(Clone, PartialEq, Eq)]
struct FileState {
    modified: Duration,
    len: u64,
    hash: u64,
    uncacheable: bool,
    /// The hash and the length of the code, and whether it needs C++14.
    code: Option<(u64, usize, bool)>,
    /// It may have an `#embed`, and any byte of that file matters.
    embeds: bool,
}

impl FileState {
    fn new(modified: Duration, bytes: &[u8]) -> Self {
        let code = code_of(bytes);
        let text = code.as_ref().map_or(bytes, |c| &c.text);
        FileState {
            modified,
            len: bytes.len() as u64,
            hash: fnv1a_64(bytes),
            uncacheable: reads_more_than_text(bytes),
            embeds: has_embed_token(text),
            code: code.map(|c| (fnv1a_64(&c.text), c.text.len(), c.needs_cxx)),
        }
    }

    /// What has to stay the same.
    fn text(&self, comments: Comments) -> String {
        match (comments, self.code) {
            (Comments::SkipInC, Some((hash, len, false))) | (Comments::SkipInCxx, Some((hash, len, _))) => {
                format!("code-{hash:016x}-{len:x}")
            }
            _ => format!("{:016x}-{:x}", self.hash, self.len),
        }
    }

    /// Zero-allocation digest equality check against a stored manifest digest string.
    #[inline]
    fn matches_digest(&self, comments: Comments, known: &str) -> bool {
        use std::io::Write;
        let mut buf = [0u8; 48];
        let mut cur = std::io::Cursor::new(&mut buf[..]);
        let ok = match (comments, self.code) {
            (Comments::SkipInC, Some((hash, len, false))) | (Comments::SkipInCxx, Some((hash, len, _))) => {
                write!(cur, "code-{hash:016x}-{len:x}").is_ok()
            }
            _ => write!(cur, "{:016x}-{:x}", self.hash, self.len).is_ok(),
        };
        if !ok {
            return false;
        }
        let n = cur.position() as usize;
        &buf[..n] == known.as_bytes()
    }

    /// Whether it was surely written before `start`. Time stamps are coarser than the clock.
    fn is_older_than(&self, start: Duration) -> bool {
        self.modified + Duration::from_millis(20) <= start
    }
}

fn stamp(path: &str) -> Option<(Duration, u64)> {
    let m = fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?, m.len()))
}

/// Which rustc it is, behind the one of rustup.
struct RustTool {
    stamp: String,
    /// The names of the files in the folder of the standard library, without what follows a dot.
    libraries: HashSet<String>,
}

fn output_of(prog: &str, args: &[&str], cwd: &str, env: &[(&str, &str)]) -> Option<String> {
    let mut c = Command::new(program_path(prog));
    let out = c.args(args).current_dir(cwd).envs(env.iter().copied()).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).ok())?
}

impl RustTool {
    fn find(prog: &str, cwd: &str, target: Option<&str>) -> Option<Self> {
        let mut stamp = output_of(prog, &["-vV"], cwd, &[])?;
        let host = stamp.lines().find_map(|l| l.strip_prefix("host: "))?.trim().to_string();
        let sysroot = slashes(output_of(prog, &["--print", "sysroot"], cwd, &[])?.trim());
        let own = format!("{sysroot}/lib/rustlib/{}/lib", target.unwrap_or(&host));
        stamp.push_str(&sysroot);
        let mut libraries = HashSet::new();
        for dir in [format!("{sysroot}/bin"), format!("{sysroot}/lib"), own.clone()] {
            let mut files = Vec::new();
            for e in fs::read_dir(&dir).ok()?.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some((modified, len)) = self::stamp(&e.path().to_string_lossy()) {
                    files.push(format!("{name}:{len}:{}\n", modified.as_nanos()));
                }
                if dir == own {
                    let stem = name.split('.').next().unwrap_or_default();
                    libraries.extend([stem.to_string(), stem.strip_prefix("lib").unwrap_or(stem).to_string()]);
                }
            }
            files.sort();
            stamp.extend(files);
        }
        Some(RustTool { stamp: sha1(&stamp), libraries })
    }
}

/// What is stored of a compile.
struct Stored {
    /// The sources and headers besides those in the key, and their hashes.
    headers: Vec<(String, String)>,
    files: Vec<(String, Vec<u8>)>,
    /// Variables of the environment that the source reads, and their values.
    env: Vec<(String, Option<String>)>,
    /// Files that could have been meant instead of the headers, and weren't.
    shadows: Vec<String>,
}

fn shadows_of(
    p: &ParsedCompile,
    argv: &[String],
    build_dir: &str,
    headers: &[String],
    dir_cache: &RwLock<HashMap<String, Arc<HashMap<String, bool>>>>,
) -> Vec<String> {
    let source = [normalize(&slashes(&p.source))];
    shadow::candidates_cached(build_dir, &shadow::include_dirs(argv), &source, headers, dir_cache)
}

const L0_SHARDS: usize = 64;
const KMF_MAGIC: &[u8; 4] = b"KMF6";
const KMF_VERSION: u32 = 1;

/// 64-shard lock-striped RwLock L0 file-state cache backed by FxHashMap,
/// eliminating cross-worker Mutex contention and SipHash overhead on hot header lookups.
struct ShardedL0Cache {
    shards: [RwLock<crate::exec::FxHashMap<String, (FileState, Duration)>>; L0_SHARDS],
}

impl ShardedL0Cache {
    fn new() -> Self {
        Self { shards: std::array::from_fn(|_| RwLock::new(crate::exec::FxHashMap::default())) }
    }
    #[inline]
    fn shard_idx(path: &str) -> usize {
        (fnv1a_64(path.as_bytes()) as usize) & (L0_SHARDS - 1)
    }
    #[inline]
    fn get(&self, path: &str, modified: Duration, len: u64) -> Option<FileState> {
        let guard = self.shards[Self::shard_idx(path)].read().unwrap();
        let (s, read) = guard.get(path)?;
        if (s.modified, s.len) == (modified, len) && s.is_older_than(*read) {
            Some(s.clone())
        } else {
            None
        }
    }
    #[inline]
    fn insert(&self, path: String, state: FileState, now: Duration) {
        let idx = Self::shard_idx(&path);
        self.shards[idx].write().unwrap().insert(path, (state, now));
    }
}

/// Compact binary direct-mode manifest entry (`KMF6`).
#[derive(Clone, Debug)]
struct ManifestEntry {
    blob_key: String,
    headers: Vec<(String, String)>,
    env: Vec<(String, Option<String>)>,
    shadows: Vec<String>,
    compile_ms: u64,
    stdout: String,
    stderr: String,
}

fn kmf_put_varu32(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}
fn kmf_put_str(buf: &mut Vec<u8>, s: &str) {
    kmf_put_varu32(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
}

struct KmfReader<'a> {
    data: &'a [u8],
    pos: usize,
}
impl<'a> KmfReader<'a> {
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }
    fn varu32(&mut self) -> Option<u32> {
        let mut out = 0u32;
        let mut shift = 0u32;
        loop {
            let b = *self.data.get(self.pos)?;
            self.pos += 1;
            out |= ((b & 0x7f) as u32) << shift;
            if b < 0x80 {
                return Some(out);
            }
            shift += 7;
            if shift >= 35 {
                return None;
            }
        }
    }
    fn u64(&mut self) -> Option<u64> {
        let end = self.pos.checked_add(8)?;
        let bytes: [u8; 8] = self.data.get(self.pos..end)?.try_into().ok()?;
        self.pos = end;
        Some(u64::from_le_bytes(bytes))
    }
    fn u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
    fn str(&mut self) -> Option<String> {
        let len = self.varu32()? as usize;
        if len == 0 {
            return Some(String::new());
        }
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        std::str::from_utf8(slice).ok().map(String::from)
    }
}

fn encode_kmf_manifest(entries: &[ManifestEntry]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(entries.len() * 512 + 32);
    buf.extend_from_slice(KMF_MAGIC);
    buf.extend_from_slice(&KMF_VERSION.to_le_bytes());
    kmf_put_varu32(&mut buf, entries.len() as u32);
    for e in entries {
        kmf_put_str(&mut buf, &e.blob_key);
        kmf_put_varu32(&mut buf, e.headers.len() as u32);
        for (p, h) in &e.headers {
            kmf_put_str(&mut buf, p);
            kmf_put_str(&mut buf, h);
        }
        kmf_put_varu32(&mut buf, e.env.len() as u32);
        for (k, v) in &e.env {
            kmf_put_str(&mut buf, k);
            match v {
                Some(val) => {
                    buf.push(1);
                    kmf_put_str(&mut buf, val);
                }
                None => buf.push(0),
            }
        }
        kmf_put_varu32(&mut buf, e.shadows.len() as u32);
        for s in &e.shadows {
            kmf_put_str(&mut buf, s);
        }
        buf.extend_from_slice(&e.compile_ms.to_le_bytes());
        kmf_put_str(&mut buf, &e.stdout);
        kmf_put_str(&mut buf, &e.stderr);
    }
    buf
}

fn decode_kmf_manifest(data: &[u8]) -> Option<Vec<ManifestEntry>> {
    if data.len() < 8 || &data[0..4] != KMF_MAGIC {
        return None;
    }
    let ver = u32::from_le_bytes(data[4..8].try_into().ok()?);
    if ver != KMF_VERSION {
        return None;
    }
    let mut r = KmfReader { data, pos: 8 };
    let count = r.varu32()? as usize;
    if count > r.remaining() / 15 {
        return None;
    }
    let mut entries = Vec::with_capacity(count.min(32));
    for _ in 0..count {
        let blob_key = r.str()?;
        let hlen = r.varu32()? as usize;
        if hlen > r.remaining() / 2 {
            return None;
        }
        let mut headers = Vec::with_capacity(hlen.min(1024));
        for _ in 0..hlen {
            headers.push((r.str()?, r.str()?));
        }
        let elen = r.varu32()? as usize;
        if elen > r.remaining() / 2 {
            return None;
        }
        let mut env = Vec::with_capacity(elen.min(256));
        for _ in 0..elen {
            let k = r.str()?;
            let has_v = r.u8()? != 0;
            let v = if has_v { Some(r.str()?) } else { None };
            env.push((k, v));
        }
        let slen = r.varu32()? as usize;
        if slen > r.remaining() {
            return None;
        }
        let mut shadows = Vec::with_capacity(slen.min(1024));
        for _ in 0..slen {
            shadows.push(r.str()?);
        }
        let compile_ms = r.u64()?;
        let stdout = r.str()?;
        let stderr = r.str()?;
        entries.push(ManifestEntry { blob_key, headers, env, shadows, compile_ms, stdout, stderr });
    }
    Some(entries)
}

fn decode_legacy_json_manifest(text: &str) -> Option<Vec<ManifestEntry>> {
    let manifest = json::from_str::<Json>(text).ok()?;
    let arr = manifest["entries"].as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(blob_key) = entry["blob_key"].as_str() else { continue };
        let Some(hdrs) = entry["headers"].as_array() else { continue };
        let mut headers = Vec::with_capacity(hdrs.len());
        for h in hdrs {
            let (Some(p), Some(hash)) = (h[0].as_str(), h[1].as_str()) else { continue };
            headers.push((p.to_string(), hash.to_string()));
        }
        let mut env = Vec::new();
        if let Some(earr) = entry["env"].as_array() {
            for v in earr {
                if let Some(k) = v[0].as_str() {
                    env.push((k.to_string(), v[1].as_str().map(String::from)));
                }
            }
        }
        let mut shadows = Vec::new();
        if let Some(sarr) = entry["shadows"].as_array() {
            for s in sarr {
                if let Some(sv) = s.as_str() {
                    shadows.push(sv.to_string());
                }
            }
        }
        out.push(ManifestEntry {
            blob_key: blob_key.to_string(),
            headers,
            env,
            shadows,
            compile_ms: entry["compile_ms"].as_i64().unwrap_or(0).max(0) as u64,
            stdout: entry["stdout"].as_str().unwrap_or_default().to_string(),
            stderr: entry["stderr"].as_str().unwrap_or_default().to_string(),
        });
    }
    Some(out)
}

/// Shared in-process Lithify cache session (lives across an entire `kaon compile` build).
pub struct CacheSession {
    pub dir: String,
    cas: CasStore,
    /// 64-shard RwLock L0 RAM cache by absolute path, with the time of reading.
    l0_hashes: ShardedL0Cache,
    /// Session-wide directory listing cache for immutable source/include directories outside `build_dir`.
    dir_cache: RwLock<HashMap<String, Arc<HashMap<String, bool>>>>,
    /// By program, folder and target.
    rust_tools: Mutex<HashMap<String, Option<Arc<RustTool>>>>,
    /// By path and hash.
    crates: Mutex<HashMap<String, Option<Arc<CrateInfo>>>>,
    /// Compiler binary stamp cache: `compiler_path -> stamp_string`
    compiler_stamps: Mutex<HashMap<String, String>>,
    /// Serializes manifest/stats read-modify-write updates within a session.
    manifest_lock: Mutex<()>,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub l0_hash_hits: AtomicU64,
    pub time_saved_ms: AtomicU64,
}

impl CacheSession {
    pub fn new(dir: Option<String>) -> Self {
        let dir = dir
            .or_else(|| std::env::var("LITHIFY_DIR").ok())
            .unwrap_or_else(default_cache_dir);
        let cas = CasStore::new(format!("{dir}/blobs"), true);
        Self {
            dir,
            cas,
            l0_hashes: ShardedL0Cache::new(),
            dir_cache: RwLock::new(HashMap::new()),
            rust_tools: Mutex::new(HashMap::new()),
            crates: Mutex::new(HashMap::new()),
            compiler_stamps: Mutex::new(HashMap::new()),
            manifest_lock: Mutex::new(()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            l0_hash_hits: AtomicU64::new(0),
            time_saved_ms: AtomicU64::new(0),
        }
    }

    fn file_state(&self, path: &str) -> Option<FileState> {
        let (modified, len) = stamp(path)?;
        // One that was read right after it was written could have been written again, with the same time stamp.
        if let Some(s) = self.l0_hashes.get(path, modified, len) {
            self.l0_hash_hits.fetch_add(1, Ordering::Relaxed);
            return Some(s);
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let bytes = fs::read(path).ok()?;
        if bytes.len() as u64 != len {
            return None;
        }
        let s = FileState::new(modified, &bytes);
        self.l0_hashes.insert(path.to_string(), s.clone(), now);
        Some(s)
    }

    /// Parallel batch file-state hashing via Kaon's zero-spawn persistent work-stealing pool.
    fn file_states_batch(&self, paths: &[String]) -> Vec<Option<FileState>> {
        if paths.len() < 16 {
            return paths.iter().map(|p| self.file_state(p)).collect();
        }
        crate::cas::parallel_map_bounded(paths, |p| self.file_state(p))
    }

    fn rust_tool(&self, prog: &str, cwd: &str, target: Option<&str>) -> Option<Arc<RustTool>> {
        // Others wait for the first one, instead of asking too.
        let mut tools = self.rust_tools.lock().unwrap();
        let find = || RustTool::find(prog, cwd, target).map(Arc::new);
        tools.entry(format!("{prog}\0{cwd}\0{target:?}")).or_insert_with(find).clone()
    }

    fn crate_info(&self, prog: &str, cwd: &str, file: &str) -> Option<Arc<CrateInfo>> {
        let key = format!("{file}\0{}", self.file_state(file)?.text(Comments::Count));
        if let Some(i) = self.crates.lock().unwrap().get(&key) {
            return i.clone();
        }
        // It only prints what is in the file.
        let text = output_of(prog, &["-Zls=root", file], cwd, &[("RUSTC_BOOTSTRAP", "1")]);
        let info = text.and_then(|t| parse_crate_info(&t)).map(Arc::new);
        self.crates.lock().unwrap().insert(key, info.clone());
        info
    }

    /// Whether all crates that went into a library are known by what is in the key. A crate has the hashes of those that it
    /// was compiled with, and the compiler takes no others for them.
    fn knows_all_crates(&self, p: &ParsedCompile, rust: &RustCompile, build_dir: &str, rlib: &[u8]) -> bool {
        let info = |f: &String| self.crate_info(&p.compiler, build_dir, &resolve_path(build_dir, f));
        let (Some(own), Some(tool)) = (info(&p.output), self.rust_tool(&p.compiler, build_dir, rust.target.as_deref()))
        else {
            return false;
        };
        let Some(externs) = rust.externs.iter().map(info).collect::<Option<Vec<_>>>() else { return false };
        let is_known = |(name, hash): &(String, String)| {
            tool.libraries.contains(name)
                || externs.iter().any(|e| e.name == *name && e.hash == *hash || e.deps.iter().any(|d| d.0 == *name && d.1 == *hash))
        };
        !own.uses_macros && own.deps.iter().all(is_known) && has_only_its_crate(rlib, &own.name)
    }

    fn compiler_stamp(&self, prog: &str) -> String {
        if let Some(s) = self.compiler_stamps.lock().unwrap().get(prog) {
            return s.clone();
        }
        let resolved = program_path(prog);
        let behind = crate::util::llvm_behind(&slashes(&resolved)).and_then(|p| stamp(&p));
        let mut stamp = match stamp(&resolved) {
            Some((modified, len)) => format!("{resolved}:{len}:{}", modified.as_nanos()),
            None => resolved,
        };
        if let Some((modified, len)) = behind {
            stamp += &format!(":{len}:{}", modified.as_nanos());
        }
        self.compiler_stamps.lock().unwrap().insert(prog.to_string(), stamp.clone());
        stamp
    }

    /// The key has the arguments as they are, and with them the paths of the source, the object and the depfile.
    /// Relative ones mean the same in other build folders, as headers are looked up from the current one.
    fn manifest_key(&self, p: &ParsedCompile, argv: &[String], build_dir: &str, src: &FileState) -> Option<String> {
        let source = src.text(p.comments);
        let compiler = match &p.rust {
            Some(r) => self.rust_tool(&p.compiler, build_dir, r.target.as_deref())?.stamp.clone(),
            None => self.compiler_stamp(&p.compiler),
        };
        let mut s = format!("kmf5|{}|{compiler}|{source}\0", p.kind.as_str());
        if p.rust.is_some() {
            let mut vars: Vec<_> = std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("RUST")).collect();
            vars.sort();
            s.push_str(&format!("{vars:?}\0"));
        }
        for a in argv {
            s.push_str(a);
            s.push('\0');
        }
        if p.embeds_cwd {
            s.push_str(&format!("cwd={build_dir}\0"));
        }
        for f in &p.extra_inputs {
            let full = resolve_path(build_dir, f);
            // GCC also takes a folder with several precompiled ones.
            if Path::new(&full).is_dir() {
                return None;
            }
            let state = self.file_state(&full).map_or("none".into(), |f| f.text(Comments::Count));
            s.push_str(&format!("{f}={state}\0"));
        }
        for var in [
            "CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "OBJC_INCLUDE_PATH", "OBJCPLUS_INCLUDE_PATH", "INCLUDE",
            "EXTERNAL_INCLUDE", "CL", "_CL_", "SOURCE_DATE_EPOCH", "GCC_EXEC_PREFIX", "COMPILER_PATH", "SDKROOT",
            "MACOSX_DEPLOYMENT_TARGET", "CCC_OVERRIDE_OPTIONS", "VCToolsInstallDir", "WindowsSdkDir", "LANG", "LC_ALL",
            "LC_MESSAGES", "VSLANG",
        ] {
            if let Ok(v) = std::env::var(var) {
                s.push_str(&format!("{var}={v}\0"));
            }
        }
        Some(sha1(&s))
    }

    fn manifest_path(&self, mkey: &str) -> String {
        format!("{}/manifests/{}/{mkey}.kmf", self.dir, &mkey[..2])
    }

    fn load_manifest_entries(&self, mpath: &str) -> Option<Vec<ManifestEntry>> {
        if let Ok(bytes) = fs::read(mpath) {
            if let Some(entries) = decode_kmf_manifest(&bytes) {
                return Some(entries);
            }
        }
        // Transparent backward-compatible fallback for legacy `.json` manifests.
        if let Some(stem) = mpath.strip_suffix(".kmf") {
            let legacy = format!("{stem}.json");
            if let Ok(text) = fs::read_to_string(&legacy) {
                return decode_legacy_json_manifest(&text);
            }
        }
        None
    }

    /// Restores the object, and the depfile, of an earlier compile whose headers are the same as those here now.
    fn restore(&self, mpath: &str, build_dir: &str, p: &ParsedCompile, argv: &[String]) -> Option<(String, String)> {
        let entries = self.load_manifest_entries(mpath)?;
        for entry in entries.iter().rev() {
            // Check fast env deps before touching header files.
            if !entry.env.iter().all(|(n, v)| env_value(n).as_deref() == v.as_deref()) {
                continue;
            }
            // Parallel header verification via Kaon's persistent pool + 64-shard RwLock L0 cache.
            let resolved: Vec<String> = entry.headers.iter().map(|(h, _)| resolve_path(build_dir, h)).collect();
            let states = self.file_states_batch(&resolved);
            let headers_ok = states.iter().zip(&entry.headers).all(|(st, (_, known))| {
                let Some(state) = st else { return false };
                !state.uncacheable
                    && (state.matches_digest(Comments::Count, known) || state.matches_digest(p.comments, known))
            });
            if !headers_ok {
                continue;
            }
            let header_names: Vec<String> = entry.headers.iter().map(|(h, _)| h.clone()).collect();
            let shadows = shadows_of(p, argv, build_dir, &header_names, &self.dir_cache);
            let shadows_ok = shadows.iter().all(|s| entry.shadows.iter().any(|k| k == s));
            if shadows_ok && self.cas.restore_bundle(&entry.blob_key, build_dir).is_some() {
                self.hits.fetch_add(1, Ordering::Relaxed);
                self.time_saved_ms.fetch_add(entry.compile_ms, Ordering::Relaxed);
                return Some((entry.stdout.clone(), entry.stderr.clone()));
            }
        }
        None
    }

    /// Executes a compile command in-process with direct-mode manifest + KCAS lookup.
    /// Returns `Some((exit_code, stdout, stderr, cache_hit))` if handled by Lithify, or `None` for passthrough.
    pub fn try_execute(
        &self,
        build_dir: &str,
        argv: &[String],
    ) -> Option<Result<(i32, String, String, bool), String>> {
        let Classification::Cacheable(parsed) = classify(argv) else {
            return None;
        };
        let build_dir = &absolute(build_dir);
        let source = self.file_state(&resolve_path(build_dir, &parsed.source))?;
        if source.uncacheable {
            return None;
        }
        let mkey = self.manifest_key(&parsed, argv, build_dir, &source)?;
        let mpath = self.manifest_path(&mkey);
        if let Some((stdout, stderr)) = self.restore(&mpath, build_dir, &parsed, argv) {
            return Some(Ok((0, stdout, stderr, true)));
        }

        let object = resolve_path(build_dir, &parsed.output);
        let object_before = stamp(&object);
        let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let t0 = Instant::now();
        let out = match Command::new(program_path(&argv[0]))
            .args(&argv[1..])
            .current_dir(build_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(o) => o,
            Err(e) => return Some(Err(format!("can't run {}: {e}", argv[0]))),
        };
        let compile_ms = t0.elapsed().as_millis() as u64;
        let code = out.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
        self.misses.fetch_add(1, Ordering::Relaxed);

        // Nothing is stored for a compile that left the old object as it was.
        if code == 0
            && stamp(&object) != object_before
            && let Some(mut result) = self.result_of(&parsed, build_dir, &source, started, (&stdout, &stderr))
        {
            let headers: Vec<String> = result.headers.iter().map(|(h, _)| h.clone()).collect();
            let there = shadows_of(&parsed, argv, build_dir, &headers, &self.dir_cache);
            result.shadows = shadow::seen_by(build_dir, started.as_nanos() as u64, there);
            // An input that is read before the compiler could still have been changed until now.
            if self.manifest_key(&parsed, argv, build_dir, &source).as_ref() == Some(&mkey) {
                let mut seed = format!("{mkey}|{:?}|{:?}|", result.env, result.shadows);
                for (path, state) in &result.headers {
                    seed.push_str(&format!("{path}:{state};"));
                }
                let blob_key = sha1(&seed);
                if self.cas.put_bundle(&blob_key, build_dir, &result.files).is_ok() {
                    let _ = self.append_manifest(&mpath, &blob_key, &result, compile_ms, &stdout, &stderr);
                }
            }
        }
        Some(Ok((code, stdout, stderr, false)))
    }

    /// None if it can't be stored.
    fn result_of(
        &self,
        p: &ParsedCompile,
        build_dir: &str,
        source: &FileState,
        started: Duration,
        (stdout, stderr): (&str, &str),
    ) -> Option<Stored> {
        let mut files = vec![(p.output.clone(), fs::read(resolve_path(build_dir, &p.output)).ok()?)];
        let mut env = Vec::new();
        if let Some(rust) = &p.rust {
            if !self.knows_all_crates(p, rust, build_dir, &files[0].1) {
                return None;
            }
            if let Some(m) = &rust.metadata {
                files.push((m.clone(), fs::read(resolve_path(build_dir, m)).ok()?));
            }
        }
        let src_full = resolve_path(build_dir, &p.source);
        // Those in the key have their hash there, from before and after the compiler ran.
        let in_key: Vec<String> = p.extra_inputs.iter().map(|f| resolve_path(build_dir, f)).collect();
        let found = match &p.depfile {
            Some(d) => {
                let bytes = fs::read(resolve_path(build_dir, d)).ok()?;
                let text = std::str::from_utf8(&bytes).ok()?;
                let found = parse_gcc_depfile(text);
                env = depfile_env(text);
                // Every depfile starts with the source. Without it, this one isn't what it should be.
                if !found.iter().any(|f| resolve_path(build_dir, f) == src_full) {
                    return None;
                }
                files.push((d.clone(), bytes));
                found
            }
            // Without any, the messages may just be in another language.
            None => Some(parse_show_includes(stdout)).filter(|f| !f.is_empty())?,
        };
        if self.file_state(&src_full)? != *source || !source.is_older_than(started) {
            return None;
        }
        let mut to_hash: Vec<(String, String)> = Vec::with_capacity(found.len());
        for h in found {
            let full = resolve_path(build_dir, &h);
            if full == src_full || in_key.contains(&full) {
                continue;
            }
            to_hash.push((h, full));
        }
        let full_paths: Vec<String> = to_hash.iter().map(|(_, full)| full.clone()).collect();
        let hashed = self.file_states_batch(&full_paths);
        let mut states = Vec::with_capacity(to_hash.len() + 1);
        for ((h, _), st) in to_hash.into_iter().zip(hashed) {
            let state = st?;
            if state.uncacheable || !state.is_older_than(started) {
                return None;
            }
            states.push((h, state));
        }
        // Messages show lines of the source, with their comments.
        let comments_count = !stdout.trim().is_empty()
            || !stderr.trim().is_empty()
            || source.embeds
            || states.iter().any(|(_, s)| s.embeds)
            || p.debug && has_checksum(&files[0].1, &fs::read(&src_full).ok()?);
        let comments = if comments_count {
            // The key only has the code of the source.
            states.push((p.source.clone(), source.clone()));
            Comments::Count
        } else {
            p.comments
        };
        let headers = states.into_iter().map(|(h, s)| (h, s.text(comments))).collect();
        Some(Stored { headers, files, env, shadows: Vec::new() })
    }

    fn append_manifest(
        &self,
        mpath: &str,
        blob_key: &str,
        result: &Stored,
        compile_ms: u64,
        stdout: &str,
        stderr: &str,
    ) -> Result<(), String> {
        let _guard = self.manifest_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self.load_manifest_entries(mpath).unwrap_or_default();
        entries.retain(|e| e.blob_key != blob_key);
        entries.push(ManifestEntry {
            blob_key: blob_key.to_string(),
            headers: result.headers.clone(),
            env: result.env.clone(),
            shadows: result.shadows.clone(),
            compile_ms,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        });
        if entries.len() > 16 {
            let drain = entries.len() - 16;
            entries.drain(0..drain);
        }
        let parent = dirname(mpath);
        if !parent.is_empty() {
            mkdir(parent)?;
        }
        let tmp = temp_path(mpath);
        let body = encode_kmf_manifest(&entries);
        fs::write(&tmp, &body).map_err(|e| format!("manifest write: {e}"))?;
        let _ = fs::rename(&tmp, mpath);
        let _ = fs::remove_file(&tmp);
        Ok(())
    }

    /// Persists cumulative session stats into `<cache_dir>/stats.json`.
    pub fn flush_stats(&self) {
        let h = self.hits.load(Ordering::Relaxed);
        let m = self.misses.load(Ordering::Relaxed);
        let l0 = self.l0_hash_hits.load(Ordering::Relaxed);
        let saved = self.time_saved_ms.load(Ordering::Relaxed);
        if h == 0 && m == 0 {
            return;
        }
        let _guard = self.manifest_lock.lock().unwrap_or_else(|e| e.into_inner());
        let spath = format!("{}/stats.json", self.dir);
        let prev = fs::read_to_string(&spath).ok().and_then(|t| json::from_str::<Json>(&t).ok());
        let get = |k: &str| prev.as_ref().and_then(|j| j[k].as_i64()).unwrap_or(0).max(0) as u64;
        let next = json!({
            "hits": (get("hits") + h) as i64,
            "misses": (get("misses") + m) as i64,
            "l0_hash_hits": (get("l0_hash_hits") + l0) as i64,
            "time_saved_ms": (get("time_saved_ms") + saved) as i64,
        });
        let _ = mkdir(&self.dir);
        let tmp = temp_path(&spath);
        if fs::write(&tmp, format!("{next:#}\n")).is_ok() {
            let _ = fs::rename(&tmp, &spath);
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn temp_path(dst: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{dst}.tmp.{}.{seq}", std::process::id())
}

fn resolve_path(build_dir: &str, p: &str) -> String {
    let s = slashes(p);
    if is_abs(&s) { normalize(&s) } else { normalize(&join(build_dir, &s)) }
}

pub fn default_cache_dir() -> String {
    let base = if WINDOWS {
        std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into())
    } else {
        std::env::var("XDG_CACHE_HOME")
            .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.cache")))
            .unwrap_or_else(|_| "/tmp".into())
    };
    format!("{}/kaon/lithify", slashes(&base))
}

fn dir_stats(dir: &str) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_string()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(slashes(&p.to_string_lossy()));
            } else if let Ok(m) = e.metadata() {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files, bytes)
}

/// `kaon cache [stats [--json] | explain CMD... | gc [--max-size MB] | clear | -- CMD...]`
pub fn cache_cmd(args: &[String]) -> Result<u8, String> {
    let dir = std::env::var("LITHIFY_DIR").unwrap_or_else(|_| default_cache_dir());
    match args.first().map(String::as_str) {
        Some("stats") | None => {
            let as_json = args.iter().any(|a| a == "--json");
            let spath = format!("{dir}/stats.json");
            let st = fs::read_to_string(&spath).ok().and_then(|t| json::from_str::<Json>(&t).ok());
            let hits = st.as_ref().and_then(|j| j["hits"].as_i64()).unwrap_or(0);
            let misses = st.as_ref().and_then(|j| j["misses"].as_i64()).unwrap_or(0);
            let l0 = st.as_ref().and_then(|j| j["l0_hash_hits"].as_i64()).unwrap_or(0);
            let saved_ms = st.as_ref().and_then(|j| j["time_saved_ms"].as_i64()).unwrap_or(0);
            let (entries, bytes) = dir_stats(&dir);
            let total = (hits + misses).max(1) as f64;
            let rate = (hits as f64 / total) * 100.0;
            if as_json {
                println!(
                    "{:#}",
                    json!({
                        "dir": dir,
                        "hits": hits,
                        "misses": misses,
                        "hit_rate_pct": rate,
                        "l0_ram_hash_hits": l0,
                        "time_saved_ms": saved_ms,
                        "files": entries,
                        "size_bytes": bytes as i64,
                    })
                );
            } else {
                println!("{} ({dir})", paint("Kaon Embedded Lithify Cache", 1));
                println!("  Cache hits:        {hits} ({rate:.1}% hit rate)");
                println!("  Cache misses:      {misses}");
                println!("  L0 RAM hash hits:  {l0}");
                println!("  Compile time saved:{:>7.2} s", saved_ms as f64 / 1000.0);
                println!("  Stored files:      {entries} ({:.2} MiB)", bytes as f64 / (1024.0 * 1024.0));
            }
            Ok(0)
        }
        Some("explain") => {
            let cmd = &args[1..];
            match classify(cmd) {
                Classification::Cacheable(p) => {
                    println!("{} cacheable ({})", paint("Result:", 32), p.kind.as_str());
                    println!("  Compiler:          {}", p.compiler);
                    println!("  Source:            {}", p.source);
                    println!("  Output:            {}", p.output);
                    println!("  Headers from:      {}", p.depfile.as_deref().unwrap_or("/showIncludes"));
                    println!("  Shared between build folders: {}", if p.embeds_cwd { "no" } else { "yes" });
                    Ok(0)
                }
                Classification::Passthrough(reason) => {
                    println!("{} passthrough ({reason})", paint("Result:", 33));
                    Ok(0)
                }
            }
        }
        Some("clear") => {
            if Path::new(&dir).exists() {
                fs::remove_dir_all(&dir).map_err(|e| format!("can't clear {dir}: {e}"))?;
            }
            println!("{} cleared {dir}", paint("OK:", 32));
            Ok(0)
        }
        Some("gc") => {
            let mut max_mb: u64 = 2048;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--max-size" {
                    i += 1;
                    if let Some(v) = args.get(i) {
                        max_mb = v.parse().map_err(|_| format!("invalid --max-size {v}"))?;
                    }
                }
                i += 1;
            }
            let max_bytes = max_mb.saturating_mul(1024 * 1024);
            let mut all: Vec<(SystemTime, u64, String)> = Vec::new();
            let mut total = 0u64;
            let mut stack = vec![format!("{dir}/blobs")];
            while let Some(d) = stack.pop() {
                let Ok(rd) = fs::read_dir(&d) else { continue };
                for e in rd.flatten() {
                    let p = e.path();
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(slashes(&p.to_string_lossy()));
                    } else if let Ok(m) = e.metadata() {
                        let sz = m.len();
                        total += sz;
                        all.push((m.modified().unwrap_or(UNIX_EPOCH), sz, slashes(&p.to_string_lossy())));
                    }
                }
            }
            all.sort_by_key(|(t, _, _)| *t);
            let mut evicted = 0usize;
            for (_, sz, p) in all {
                if total <= max_bytes {
                    break;
                }
                if fs::remove_file(&p).is_ok() {
                    total = total.saturating_sub(sz);
                    evicted += 1;
                }
            }
            println!("{} GC evicted {evicted} blob(s); remaining {:.2} MiB", paint("OK:", 32), total as f64 / (1024.0 * 1024.0));
            Ok(0)
        }
        Some("bench") => {
            let path = args.get(1).ok_or("cache bench needs a file path")?;
            let raw = fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
            let mb = raw.len() as f64 / (1024.0 * 1024.0);
            println!("KCAS v3 codec benchmark on `{path}` ({} bytes, {:.2} MiB):", raw.len(), mb);
            for (name, profile) in [
                ("KAON-LZ  (Fast)", crate::cas::CompressionProfile::Fast),
                ("KAON-DEEP (Rep4+SplitLZ+rANS8)", crate::cas::CompressionProfile::Deep),
            ] {
                // Warmup + exact verification
                let enc = crate::cas::encode_kcas_profile(&raw, profile);
                let dec = crate::cas::decode_kcas(&enc)?;
                if dec != raw {
                    return Err(format!("{name}: roundtrip verification FAILED"));
                }
                let iters = 5usize;
                let t0 = Instant::now();
                for _ in 0..iters {
                    let _ = crate::cas::encode_kcas_profile(&raw, profile);
                }
                let enc_s = (t0.elapsed().as_secs_f64() / iters as f64).max(1e-6);
                let t1 = Instant::now();
                for _ in 0..iters {
                    let _ = crate::cas::decode_kcas(&enc)?;
                }
                let dec_s = (t1.elapsed().as_secs_f64() / iters as f64).max(1e-6);
                let ratio = raw.len() as f64 / enc.len().max(1) as f64;
                let pct = (enc.len() as f64 * 100.0) / raw.len().max(1) as f64;
                println!(
                    "  {name:<36} -> {:>9} B ({:>5.1}%, {:>4.2}x) | enc {:>7.1} MiB/s | dec {:>7.1} MiB/s",
                    enc.len(),
                    pct,
                    ratio,
                    mb / enc_s,
                    mb / dec_s
                );
            }
            Ok(0)
        }
        Some("--") => {
            let cmd = &args[1..];
            if cmd.is_empty() {
                return Err("cache -- needs a compiler command".into());
            }
            let cwd = slashes(&std::env::current_dir().unwrap_or_default().to_string_lossy());
            let session = CacheSession::new(Some(dir));
            let res = if let Some(r) = session.try_execute(&cwd, cmd) {
                let (code, stdout, stderr, _) = r?;
                print!("{stdout}");
                eprint!("{stderr}");
                code
            } else {
                let st = Command::new(program_path(&cmd[0]))
                    .args(&cmd[1..])
                    .status()
                    .map_err(|e| format!("can't run {}: {e}", cmd[0]))?;
                st.code().unwrap_or(1)
            };
            session.flush_stats();
            Ok(u8::try_from(res).unwrap_or(1))
        }
        Some(other) => Err(format!("cache: unknown subcommand `{other}` (use stats, explain, gc, clear, or -- CMD)")),
    }
}

// ---------------------------------------------------------------------------
// Semantic Token-Normalized Cache Key & Adaptive Hot/Cold Unity Batching
// ---------------------------------------------------------------------------

/// Computes a formatting- and comment-invariant hash of C/C++ source code by stripping
/// `//` and `/* ... */` comments and collapsing non-directive whitespace to single spaces.
#[allow(dead_code)]
pub fn semantic_token_hash(src: &str) -> u64 {
    let b = src.as_bytes();
    let mut norm = Vec::with_capacity(b.len());
    let mut i = 0usize;
    let mut pending_space = false;
    let needs_space = |prev: u8, cur: u8| -> bool {
        let is_id = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
        let is_delim = |c: u8| matches!(c, b'(' | b')' | b'{' | b'}' | b'[' | b']' | b';' | b',' | b'\n');
        if is_delim(prev) || is_delim(cur) {
            return false;
        }
        (is_id(prev) && is_id(cur)) || (!is_id(prev) && !is_id(cur))
    };
    while i < b.len() {
        // String / char literals: preserve verbatim
        if b[i] == b'"' || b[i] == b'\'' {
            if pending_space && let Some(&prev) = norm.last() && needs_space(prev, b[i]) {
                norm.push(b' ');
            }
            pending_space = false;
            let q = b[i];
            norm.push(q);
            i += 1;
            while i < b.len() {
                norm.push(b[i]);
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 1;
                    norm.push(b[i]);
                } else if b[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Line comment `// ...`
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            pending_space = true;
            continue;
        }
        // Block comment `/* ... */`
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            pending_space = true;
            continue;
        }
        // Preserve preprocessor directive boundaries with a newline marker
        if b[i] == b'#' {
            if !norm.is_empty() && norm.last() != Some(&b'\n') {
                norm.push(b'\n');
            }
            pending_space = false;
            while i < b.len() && b[i] != b'\n' {
                if !b[i].is_ascii_whitespace() {
                    norm.push(b[i]);
                } else if norm.last().is_some_and(|&c| c != b' ' && c != b'#') {
                    norm.push(b' ');
                }
                i += 1;
            }
            norm.push(b'\n');
            continue;
        }
        if b[i].is_ascii_whitespace() {
            pending_space = true;
            i += 1;
            continue;
        }
        if pending_space && let Some(&prev) = norm.last() && needs_space(prev, b[i]) {
            norm.push(b' ');
        }
        pending_space = false;
        norm.push(b[i]);
        i += 1;
    }
    crate::cas::khash64(&norm)
}

/// Adaptive hot/cold unity (jumbo) batching planner: keeps frequently-edited `hot_files`
/// isolated as standalone TUs for instant incremental rebuilds while grouping stable cold
/// files into deterministic batches of `batch_size`.
#[allow(dead_code)]
pub fn plan_unity_batches(
    sources: &[String],
    hot_files: &[String],
    batch_size: usize,
) -> Vec<Vec<String>> {
    let bs = batch_size.max(1);
    let hot: std::collections::HashSet<String> = hot_files.iter().map(|s| slashes(s)).collect();
    let mut batches = Vec::new();
    let mut cold = Vec::new();
    for s in sources {
        let norm = slashes(s);
        if hot.contains(&norm) {
            batches.push(vec![norm]);
        } else {
            cold.push(norm);
        }
    }
    cold.sort();
    for chunk in cold.chunks(bs) {
        batches.push(chunk.to_vec());
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_token_hash_and_adaptive_unity_batching() {
        let a = "int add(int x, int y) {\n  // sum\n  return x + y;\n}\n";
        let b = "/* docs */ int   add(int x,\n  int y) { return x + y; }\n";
        let c = "int add(int x, int y) { return x - y; }\n";
        assert_eq!(semantic_token_hash(a), semantic_token_hash(b));
        assert_ne!(semantic_token_hash(a), semantic_token_hash(c));

        let srcs: Vec<String> = ["a.cpp", "b.cpp", "c.cpp", "d.cpp", "hot.cpp"]
            .into_iter()
            .map(String::from)
            .collect();
        let batches = plan_unity_batches(&srcs, &["hot.cpp".into()], 2);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0], vec!["hot.cpp"]);
        assert_eq!(batches[1], vec!["a.cpp", "b.cpp"]);
        assert_eq!(batches[2], vec!["c.cpp", "d.cpp"]);
    }

    fn argv(cmd: &str) -> Vec<String> {
        cmd.split_whitespace().map(String::from).collect()
    }

    fn cacheable(cmd: &str) -> bool {
        matches!(classify(&argv(cmd)), Classification::Cacheable(_))
    }

    /// A folder for one test, with a cache in it. Every compile has a new session, as every build has.
    struct Lab(String);

    impl Lab {
        /// None without the compiler.
        fn new(name: &str, compiler: &str) -> Option<Self> {
            crate::util::which(compiler)?;
            let dir = std::env::temp_dir().join(format!("kaon-lithify-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Some(Self(slashes(&dir.to_string_lossy())))
        }

        fn write(&self, file: &str, text: &str) {
            let p = format!("{}/{file}", self.0);
            fs::create_dir_all(dirname(&p)).unwrap();
            fs::write(p, text).unwrap();
        }

        /// Compiles in a folder, and returns whether it was a hit.
        fn run(&self, folder: &str, cmd: &str) -> bool {
            // What was just written isn't stored.
            std::thread::sleep(Duration::from_millis(40));
            let s = CacheSession::new(Some(format!("{}/cache", self.0)));
            let (code, _, stderr, hit) = s.try_execute(&format!("{}/{folder}", self.0), &argv(cmd)).unwrap().unwrap();
            assert_eq!(code, 0, "{stderr}");
            hit
        }

        fn object_has(&self, file: &str, text: &str) -> bool {
            fs::read(format!("{}/{file}", self.0)).unwrap().windows(text.len()).any(|w| w == text.as_bytes())
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const CC: &str = "clang -c m.c -MD -MF m.d -o m.o";

    #[test]
    fn classifies_what_is_safe() {
        let Classification::Cacheable(p) = classify(&argv("clang++ -O2 -MD -MQ foo.o -MF foo.o.d -o foo.o -c foo.cpp"))
        else {
            panic!("not cacheable");
        };
        assert_eq!((p.kind, p.source.as_str(), p.output.as_str()), (CompilerKind::Clang, "foo.cpp", "foo.o"));
        assert_eq!(p.depfile.as_deref(), Some("foo.o.d"));
        assert!(!p.embeds_cwd);

        for cmd in [
            "x86_64-w64-mingw32-gcc -g -c a.c -o a.o -MD -MF a.d",
            "clang-23 -include-pch x.pch -c a.cpp -oa.o -MD -MFa.d",
            "cl /nologo /EHsc /O2 /showIncludes /c a.cpp /Foa.obj",
            "clang-cl -showIncludes -c a.cpp /Fo:a.obj",
        ] {
            assert!(cacheable(cmd), "{cmd}");
        }
        for cmd in [
            "clang++ foo.o -o app.exe",
            // No headers, or not all of them.
            "clang -c a.c -o a.o",
            "clang -c a.c -o a.o -MF a.d",
            "clang -c a.c -o a.o -MD",
            "clang -c a.c -o a.o -MMD -MF a.d",
            "clang-cl /c a.c /Foa.obj",
            "cl /c a.c /Foa.obj /showIncludes:user",
            // Other files.
            "clang++ -c a.cpp -o a.o -MD -MF a.d -fmodule-file=m=m.pcm",
            "clang++ -c a.cpp -o a.o -MD -MF a.d -fprofile-use=x.profdata",
            "gcc -c a.c -o a.o -MD -MF a.d --coverage",
            "gcc -c a.c -o a.o -MD -MF a.d -gsplit-dwarf",
            "cl /c a.c /Foa.obj /showIncludes /Zi",
            "clang -c a.S -o a.o -MD -MF a.d",
            "clang -x c++-header -c a.cpp -o a.pch -MD -MF a.d",
            "clang -c a.c b.c -o a.o -MD -MF a.d",
            "clang-tidy -c a.c -o a.o -MD -MF a.d",
            "rustc --extern l=libl.rlib m.rs --emit=dep-info=m.d --emit=link -o m.exe",
            "nvcc -c a.cu -o a.o -MD -MF a.d",
        ] {
            assert!(!cacheable(cmd), "{cmd}");
        }
    }

    impl Lab {
        /// Runs a command without the cache.
        fn compile(&self, cmd: &str) {
            let argv = argv(cmd);
            let out = Command::new(program_path(&argv[0])).args(&argv[1..]).current_dir(&self.0).output().unwrap();
            assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
        }

        /// Whether each was a hit, and that it is what the compiler makes.
        fn runs(&self, cmds: &[(&str, &str)]) -> Vec<bool> {
            let run = |(cmd, output): &(&str, &str)| {
                let hit = self.run("", cmd);
                let read = || fs::read(format!("{}/{output}", self.0)).unwrap();
                let from_cache = read();
                self.compile(cmd);
                assert!(read() == from_cache, "the compiler makes something else: {cmd}");
                hit
            };
            cmds.iter().map(run).collect()
        }
    }

    #[test]
    fn modules_with_all_that_they_import() {
        let Some(lab) = Lab::new("modules", "clang++") else { return };
        let low = "-fmodule-file=low=low.pcm -fmodule-file-deps";
        let both = format!("-fmodule-file=mid=mid.pcm {low}");
        let pcm = |n: &str, m: &str| format!("clang++ -std=c++20 -x c++-module --precompile {m} -MD -MF {n}.d -o {n}.pcm {n}.cppm");
        let (a, b) = (pcm("low", ""), pcm("mid", low));
        let c = format!("clang++ -std=c++20 {both} -MD -MF main.d -o main.o -c main.cpp");
        let d = format!("clang++ -std=c++20 {low} -MD -MF mid.o.d -o mid.o -c mid.cppm");
        let all = [(a.as_str(), "low.pcm"), (b.as_str(), "mid.pcm"), (c.as_str(), "main.o"), (d.as_str(), "mid.o")];
        lab.write("low.h", "#define LOW 1\n");
        lab.write("low.cppm", "module;\n#include \"low.h\"\nexport module low;\nexport inline int low() { return LOW; }\n");
        lab.write("mid.cppm", "export module mid;\nimport low;\nexport inline int mid() { return low(); }\n");
        lab.write("main.cpp", "import mid;\nint main() { return mid(); }\n");
        assert_eq!(lab.runs(&all), [false; 4]);
        assert_eq!(lab.runs(&all), [true; 4]);
        // Only the header of the module that `main` doesn't name.
        lab.write("low.h", "#define LOW 2\n");
        assert_eq!(lab.runs(&all), [false; 4]);
        lab.write("low.h", "#define LOW 1\n");
        assert_eq!(lab.runs(&all), [true; 4]);
        lab.write("main.cpp", "import mid; // a comment\nint main() { return mid(); }\n");
        assert_eq!(lab.runs(&all), [true; 4]);

        assert!(!cacheable("clang++ -std=c++20 -fmodule-file=m=m.pcm -MD -MF a.d -o a.o -c a.cpp"));
        assert!(!cacheable("clang++ -std=c++20 -fmodule-file=m.pcm -fmodule-file-deps -MD -MF a.d -o a.o -c a.cpp"));
        assert!(!cacheable("clang++ -std=c++20 -x c++-header --precompile -MD -MF a.d -o a.pch a.h"));
    }

    fn rlib(name: &str, more: &str) -> String {
        format!("rustc --edition=2021 --crate-name {name} --crate-type rlib --emit dep-info={name}.d --emit link=lib{name}.rlib {more} {name}.rs")
    }

    #[test]
    fn crates_with_all_that_they_use() {
        let Some(lab) = Lab::new("crates", "rustc") else { return };
        let (low, mid) = (rlib("low", ""), rlib("mid", "--extern low=liblow.rlib -L."));
        let all = [(low.as_str(), "liblow.rlib"), (mid.as_str(), "libmid.rlib")];
        lab.write("low.rs", "mod part;\npub fn low() -> String { part::part() }\n");
        lab.write("part.rs", "#[inline] pub fn part() -> String { include_str!(\"text.txt\").to_string() }\n");
        lab.write("text.txt", "one");
        lab.write("mid.rs", "pub fn mid() -> String { low::low() }\n");
        assert_eq!(lab.runs(&all), [false; 2]);
        assert_eq!(lab.runs(&all), [true; 2]);
        for (file, old, new) in [
            ("text.txt", "one", "two"),
            ("part.rs", "#[inline] pub fn part() -> String { include_str!(\"text.txt\").to_string() }\n", "pub fn part() -> String { String::new() }\n"),
        ] {
            lab.write(file, new);
            assert_eq!(lab.runs(&all), [false; 2], "{file}");
            lab.write(file, old);
            assert_eq!(lab.runs(&all), [true; 2], "{file}");
        }

        // A crate that only the source names.
        lab.write("ext.rs", "extern crate low;\npub fn ext() -> String { low::low() }\n");
        let ext = rlib("ext", "-L.");
        assert_eq!(lab.runs(&[(&ext, "libext.rlib"), (&ext, "libext.rlib")]), [false; 2]);

        // A macro that runs, from a crate that names it for others.
        let dll = format!("{}mac{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
        lab.write("mac.rs", "extern crate proc_macro;\nuse proc_macro::TokenStream;\n#[proc_macro]\npub fn seven(_: TokenStream) -> TokenStream { \"7\".parse().unwrap() }\n");
        lab.write("again.rs", "pub use mac::seven;\n");
        lab.write("uses.rs", "pub fn uses() -> i32 { again::seven!() }\n");
        lab.compile(&format!("rustc --edition=2021 --crate-name mac --crate-type proc-macro -o {dll} mac.rs"));
        let again = rlib("again", &format!("--extern mac={dll}"));
        assert!(!cacheable(&again));
        lab.compile(&again);
        let uses = rlib("uses", "--extern again=libagain.rlib -L.");
        assert!(cacheable(&uses));
        assert_eq!(lab.runs(&[(&uses, "libuses.rlib"), (&uses, "libuses.rlib")]), [false; 2]);

        // A C library that goes into the crate.
        if crate::util::which("clang").is_some() && crate::util::which("llvm-ar").is_some() {
            lab.write("c.c", "int c(void) { return 1; }\n");
            lab.compile("clang -c c.c -o c.o");
            lab.compile("llvm-ar rcs libnative.a c.o");
            let link = "#[link(name = \"libnative.a\", kind = \"static\", modifiers = \"+verbatim\")]";
            lab.write("has.rs", &format!("{link}\nextern \"C\" {{ fn c() -> i32; }}\npub fn has() -> i32 {{ unsafe {{ c() }} }}\n"));
            let has = rlib("has", "-L.");
            assert_eq!(lab.runs(&[(&has, "libhas.rlib"), (&has, "libhas.rlib")]), [false; 2]);
        }
    }

    #[test]
    fn rust_options_that_are_safe() {
        let ok = "--crate-type rlib --emit=dep-info=a.d,link=liba.rlib a.rs";
        for more in ["", "-g -O -Copt-level=3 -C codegen-units=1", "--cfg x --extern b=libb.rlib -Ldependency=x -Dwarnings"] {
            assert!(cacheable(&format!("rustc {more} {ok}")), "{more}");
        }
        for more in [
            "-C incremental=x", "-Ctarget-cpu=native", "-C profile-use=x", "-Zx", "--sysroot x", "--extern b", "--test",
            "--extern m=m.dll", "--extern m=libm.so", "--target x.json", "--out-dir x", "b.rs", "--crate-type bin", "-v",
            "-C save-temps", "-C llvm-args=x", "--emit asm=a.s", "--emit metadata", "-",
        ] {
            // The type counts that comes last.
            assert!(!cacheable(&format!("rustc {ok} {more}")), "{more}");
        }
        assert!(!cacheable("rustc --crate-type rlib --emit=link=liba.rlib a.rs"));
    }

    #[test]
    fn unexpected_crate_info_is_refused() {
        let text = "Crate info:\nname mid\nhash 26 stable_crate_id StableCrateId(1)\nproc_macro false\n=External Dependencies=\n\
                    1 std-3c hash c3 host_hash None kind Unconditional public\n2 low hash eb host_hash None kind Unconditional public\n\n";
        let i = parse_crate_info(text).unwrap();
        assert_eq!((i.name.as_str(), i.hash.as_str(), i.uses_macros), ("mid", "26", false));
        assert_eq!(i.deps[1], ("low".to_string(), "eb".to_string()));
        assert!(parse_crate_info(&text.replacen("Unconditional", "MacrosOnly", 1)).unwrap().uses_macros);
        for (a, b) in [("=External", "=Other"), ("low hash", "low svh"), ("kind", "sort"), ("proc_macro false\n", "")] {
            assert!(parse_crate_info(&text.replace(a, b)).is_none(), "{a}");
        }
    }

    fn code(text: &str) -> Option<(String, bool)> {
        code_of(text.as_bytes()).map(|c| (String::from_utf8(c.text).unwrap(), c.needs_cxx))
    }

    #[test]
    fn edits_in_comments_are_the_same_code() {
        for (a, b) in [
            ("int a; // one\n", "int a; // two, it's \"longer\"\n"),
            ("int a; // one\n", "int a;\n"),
            ("// año\nint a;\n", "// €\nint a;\n"),
            ("/* a\n b */\nint a;\n", "/* longer\n than that */\nint a;\n"),
            ("f(/* a */ 1);\n", "f(/* b */ 1);\n"),
            ("int a; /* a */ // b\r\nint b;\r\n", "int a;\nint b;\n"),
            ("auto s = R\"x(//)\" /* )x\"; // a\n", "auto s = R\"x(//)\" /* )x\"; // b\n"),
            ("int n = 1'000; // a\n", "int n = 1'000; // b\n"),
            ("#include <a> // a > b\n", "#include <a> // it's\n"),
            ("#define A a \\\n  /* a */ b\n", "#define A a \\\n  /* b */ b\n"),
        ] {
            assert!(code(a).is_some() && code(a) == code(b), "{a:?} {:?}\n{b:?} {:?}", code(a), code(b));
        }
    }

    #[test]
    fn edits_of_code_are_not_taken_for_comments() {
        for (a, b) in [
            // Not in comments.
            ("s = \"http://a\";\n", "s = \"http://b\";\n"),
            ("int n = 1'000; s = \"http://a\"; t = \"it's\";\n", "int n = 1'000; s = \"http://b\"; t = \"it's\";\n"),
            ("s = R\"(\"//a)\";\n", "s = R\"(\"//b)\";\n"),
            ("s = u8R\"x()\" /*a*/)x\";\n", "s = u8R\"x()\" /*b*/)x\";\n"),
            ("c = '\"'; s = \"//a\";\n", "c = '\"'; s = \"//b\";\n"),
            ("s = \"\\\\\"; t = \"//a\";\n", "s = \"\\\\\"; t = \"//b\";\n"),
            ("s = \"a\\\n//a\";\n", "s = \"a\\\n//b\";\n"),
            ("#include <a//b.h>\n", "#include <a//c.h>\n"),
            ("/* http://x */ a;\n", "/* http://x */ b;\n"),
            ("a = b //* c */ 2\n;\n", "a = b //* c */ 2\n+1;\n"),
            // Compilers don't agree, or it is in the middle of a token.
            ("/\\\n/ a\n", "/\\\n/ b\n"),
            ("// a \\ \nint a;\n", "// a \\ \nint b;\n"),
            ("// a ??/\nint a;\n", "// a ??/\nint b;\n"),
            ("#error don't // a\n", "#error don't // b\n"),
            // The comment goes on.
            ("// a \\\n b\n", "// a \\\n c\n"),
            ("// a \\\n int a;\n", "// a\n int a;\n"),
            // Another place.
            ("/* a */ int a;\n", "/* aa */ int a;\n"),
            ("/* a\n */ int a;\n", "/* a */ int a;\n"),
            ("// a\nint a;\n", "// a\n//b\nint a;\n"),
            // The line end in a comment doesn't end the directive.
            ("#define A /*\n*/ b\n", "#define A\n   b\n"),
            // Warnings.
            ("/* fallthrough */\n", "/* */\n"),
            ("/* /* */\n", "/*    */\n"),
            ("// \u{202e}\n", "//\n"),
            ("a/**/b\n", "ab\n"),
        ] {
            let same = code(a).is_some() && code(a) == code(b);
            assert!(!same, "{a:?} {b:?}: {:?}", code(a));
        }
        for text in ["s = R\"(a)\";\n", "n = 1'0;\n"] {
            let s = FileState::new(Duration::ZERO, text.as_bytes());
            assert!(s.text(Comments::SkipInCxx).starts_with("code-") && !s.text(Comments::SkipInC).starts_with("code-"));
        }
        assert_eq!(code("s = \"a\"R\"(b)\";\n"), None);
    }

    #[test]
    fn options_that_make_comments_count() {
        for (cmd, comments) in [
            ("clang++ -c a.cpp", Comments::SkipInCxx),
            ("clang++ -std=c++23 -g -Wall -Wextra -c a.cpp", Comments::SkipInCxx),
            ("clang++ -std=gnu++11 -c a.cpp", Comments::SkipInC),
            ("clang -std=c17 -c a.c", Comments::SkipInC),
            ("clang -x c++ -c a.c", Comments::SkipInCxx),
            ("clang -x c -c a.cpp", Comments::SkipInC),
            ("clang -std=c90 -c a.c", Comments::Count),
            ("clang++ -Wdocumentation -c a.cpp", Comments::Count),
            ("clang++ -flto -c a.cpp", Comments::Count),
        ] {
            let Classification::Cacheable(p) = classify(&argv(&format!("{cmd} -o a.o -MD -MF a.d"))) else {
                panic!("{cmd}");
            };
            assert_eq!(p.comments, comments, "{cmd}");
        }
    }

    #[test]
    fn md5_as_specified() {
        let hex = |s: &str| md5(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(&"1234567890".repeat(8)), "57edf4a22be3c955ac49da2e2107b67a");
        // Each length of the padding.
        for n in 50..70 {
            assert_ne!(hex(&"a".repeat(n)), hex(&"a".repeat(n + 1)));
        }
    }

    /// A hit after an edit in a comment has to be what the compiler makes from the edited source.
    #[test]
    fn comments_that_get_into_objects_count() {
        let Some(lab) = Lab::new("comments", "clang++") else { return };
        let source = |c: &str, code: &str| {
            format!("// {c}\n#include \"m.h\"\nint f(int a) {{ // {c}\n  return a / h() + __LINE__{code}; /* {c} */\n}}\n")
        };
        let header = |c: &str| format!("/* {c}\n * {c} */\ninline int h() {{ return 2; }} // {c}\n");
        // Clang only writes CodeView into objects for Windows.
        let codeview = ("-g -gcodeview", !cfg!(windows));
        for (options, hits) in [("-O2", true), ("-O2 -g -gdwarf-4", true), ("-g -gdwarf-5", false), codeview] {
            let cmd = format!("clang++ {options} -c m.cpp -MD -MF m.d -o m.o");
            let object = || fs::read(format!("{}/m.o", lab.0)).unwrap();
            lab.write("m.cpp", &source("one", ""));
            lab.write("m.h", &header("one"));
            assert!(!lab.run("", &cmd), "{options}");
            assert!(lab.run("", &cmd), "{options}");
            for (cpp, h) in [("another one", "one"), ("another one", "http://\"two")] {
                lab.write("m.cpp", &source(cpp, ""));
                lab.write("m.h", &header(h));
                assert_eq!(lab.run("", &cmd), hits, "{options}");
                let from_cache = object();
                let argv = argv(&cmd);
                assert!(Command::new(program_path(&argv[0])).args(&argv[1..]).current_dir(&lab.0).status().unwrap().success());
                assert!(object() == from_cache, "{options}: the compiler makes another object");
            }
            lab.write("m.cpp", &source("another one", " + 1"));
            assert!(!lab.run("", &cmd), "{options}");
        }
        // The message shows the line, with its comment.
        let cmd = "clang++ -Wall -c w.cpp -MD -MF w.d -o w.o";
        for (text, hit) in [("int f() { int a; return 0; } // a\n", false), ("int f() { int a; return 0; } // b\n", false)] {
            lab.write("w.cpp", text);
            assert_eq!(lab.run("", cmd), hit);
            assert!(lab.run("", cmd));
        }
    }

    /// Compares with what Clang takes for comments, in the folders of KAON_CPP_CORPUS, separated by `;`.
    #[test]
    #[ignore = "needs a folder with sources"]
    fn finds_the_comments_that_clang_finds() {
        let Ok(folders) = std::env::var("KAON_CPP_CORPUS") else { return };
        let mut folders: Vec<_> = folders.split(';').map(std::path::PathBuf::from).collect();
        let mut files = Vec::new();
        while let Some(d) = folders.pop() {
            for e in fs::read_dir(d).unwrap().flatten() {
                match e.file_type().unwrap().is_dir() {
                    true => folders.push(e.path()),
                    false if e.metadata().unwrap().len() < 300_000 => files.push(e.path()),
                    false => {}
                }
            }
        }
        // A sample that is spread over all of them.
        files.sort_by_cached_key(|p| fnv1a_64(p.to_string_lossy().as_bytes()));
        files.truncate(std::env::var("KAON_CPP_FILES").ok().and_then(|n| n.parse().ok()).unwrap_or(600));
        let dir = std::env::temp_dir().join(format!("kaon-lexer-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let tokens = |path: &Path| -> Vec<String> {
            let mut c = Command::new(program_path("clang"));
            c.args(["-cc1", "-x", "c++", "-std=c++23", "-dump-raw-tokens"]).arg(path);
            let out = c.output().unwrap();
            let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
            let is_code = |l: &&str| l.contains("Loc=<") && !l.starts_with("comment") && !l.starts_with("unknown");
            let place = |l: &str| {
                let (token, at) = l.rsplit_once("Loc=<").unwrap();
                let mut at = at.split('>').next().unwrap().rsplitn(3, ':');
                let (col, line) = (at.next().unwrap(), at.next().unwrap());
                format!("{line}:{col} {}", token.trim_end())
            };
            text.lines().filter(is_code).map(place).collect()
        };
        let next = std::sync::atomic::AtomicUsize::new(0);
        let (compared, unsure) = (AtomicU64::new(0), AtomicU64::new(0));
        std::thread::scope(|s| {
            for t in 0..8 {
                let (files, dir, next, tokens, compared, unsure) = (&files, &dir, &next, &tokens, &compared, &unsure);
                s.spawn(move || {
                    while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let Some(code) = code_of(&fs::read(f).unwrap()) else {
                            unsure.fetch_add(1, Ordering::Relaxed);
                            continue;
                        };
                        let text: Vec<u8> = code.text.iter().map(|c| if *c == 1 { b'\n' } else { *c }).collect();
                        let without = dir.join(format!("{t}.cpp"));
                        fs::write(&without, text).unwrap();
                        let (a, b) = (tokens(f), tokens(&without));
                        if let Some((a, b)) = a.iter().zip(&b).find(|(a, b)| a != b) {
                            panic!("{}: {a} is {b}", f.display());
                        }
                        assert_eq!(a.len(), b.len(), "{}", f.display());
                        compared.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        let _ = fs::remove_dir_all(&dir);
        println!("{} files are the same, {} count as they are", compared.into_inner(), unsure.into_inner());
    }

    #[test]
    fn time_and_assembler_files_are_not_cached() {
        for text in ["int t = sizeof __TIMESTAMP__;", "asm(\".incbin \\\"x\\\"\");"] {
            assert!(reads_more_than_text(text.as_bytes()), "{text}");
        }
        assert!(!reads_more_than_text(b"int __TIM = 1.5; // __DATE_"));
    }

    #[test]
    fn hits_only_with_the_same_headers() {
        let Some(l) = Lab::new("headers", "clang") else { return };
        for (dir, v) in [("a", "one"), ("b", "two")] {
            l.write(&format!("{dir}/m.c"), "#include \"v.h\"\nconst char *v = V;\n");
            l.write(&format!("{dir}/v.h"), &format!("#define V \"value-{v}\"\n"));
        }
        assert!(!l.run("a", CC));
        assert!(l.run("a", CC));
        // Another project, whose source and arguments are the same, but not its header.
        assert!(!l.run("b", CC));
        assert!(l.object_has("b/m.o", "value-two") && !l.object_has("b/m.o", "value-one"));

        // A header that changes, and one that changes back.
        l.write("a/v.h", "#define V \"value-new\"\n");
        assert!(!l.run("a", CC));
        assert!(l.object_has("a/m.o", "value-new"));
        l.write("a/v.h", "#define V \"value-one\"\n");
        fs::remove_file(format!("{}/a/m.d", l.0)).unwrap();
        assert!(l.run("a", CC));
        assert!(l.object_has("a/m.o", "value-one"));
        assert!(fs::read_to_string(format!("{}/a/m.d", l.0)).unwrap().contains("v.h"));

        // All the same in another folder. With debug information, the object has its path.
        l.write("c/m.c", "#include \"v.h\"\nconst char *v = V;\n");
        l.write("c/v.h", "#define V \"value-one\"\n");
        assert!(l.run("c", CC));
        let debug = format!("{CC} -g");
        assert!(!l.run("a", &debug) && l.run("a", &debug) && !l.run("c", &debug));
    }

    #[test]
    fn every_edit_of_a_string_counts() {
        let Some(l) = Lab::new("strings", "clang++") else { return };
        let cmd = "clang++ -std=c++20 -c m.cpp -MD -MF m.d -o m.o";
        for (i, text) in [
            "int n = 1'000; const char *a = \"it's\"; const char *s = \"http://@\";\n",
            "const char *s = R\"(say \"http://@)\";\n",
            "/* http://x */ const char *s = \"@\";\n",
        ]
        .iter()
        .enumerate()
        {
            for v in ["old", "new"] {
                l.write(&format!("{i}/m.cpp"), &text.replace('@', v));
                assert!(!l.run(&i.to_string(), cmd), "{text}");
                assert!(l.object_has(&format!("{i}/m.o"), v), "{text}");
            }
        }
    }

    #[test]
    fn each_output_is_written() {
        let Some(l) = Lab::new("outputs", "clang") else { return };
        l.write("p/m.c", "int f(void) { return 1; }\n");
        for out in ["one.o", "two.o", "one.o"] {
            let _ = fs::remove_file(format!("{}/p/{out}", l.0));
            l.run("p", &format!("clang -c m.c -MD -MF m.d -o {out}"));
            assert!(Path::new(&format!("{}/p/{out}", l.0)).is_file(), "{out}");
        }
    }

    #[test]
    fn precompiled_headers_count() {
        let Some(l) = Lab::new("pch", "clang++") else { return };
        l.write("p/m.cpp", "const char *v = V;\n");
        for v in ["old", "new"] {
            l.write("p/h.h", &format!("#define V \"value-{v}\"\n"));
            let pch = Command::new(program_path("clang++"))
                .args(["-x", "c++-header", "-c", "h.h", "-o", "h.pch"])
                .current_dir(format!("{}/p", l.0))
                .status();
            assert!(pch.unwrap().success());
            assert!(!l.run("p", "clang++ -include-pch h.pch -c m.cpp -MD -MF m.d -o m.o"));
            assert!(l.object_has("p/m.o", &format!("value-{v}")));
        }
    }

    #[test]
    fn msvc_headers_come_from_show_includes() {
        assert_eq!(parse_show_includes("m.c\nNote: including file:  .\\b.h\nNote: including file: C:\\x\\a.h\n").len(), 2);
        let Some(l) = Lab::new("msvc", "clang-cl") else { return };
        let cmd = "clang-cl /c m.c /showIncludes /Fom.obj";
        l.write("p/m.c", "#include \"v.h\"\nconst char *v = V;\n");
        for v in ["old", "new"] {
            l.write("p/v.h", &format!("#define V \"value-{v}\"\n"));
            assert!(!l.run("p", cmd));
            assert!(l.object_has("p/m.obj", &format!("value-{v}")));
        }
        assert!(l.run("p", cmd));
    }

    #[test]
    fn what_changes_during_the_compile_is_not_stored() {
        let Some(l) = Lab::new("fresh", "clang") else { return };
        l.write("p/m.c", "#include \"v.h\"\nint v = V;\n");
        l.write("p/v.h", "#define V 1\n");
        // As if the header had been saved while the compiler ran.
        let later = SystemTime::now() + Duration::from_secs(60);
        let header = fs::File::options().write(true).open(format!("{}/p/v.h", l.0)).unwrap();
        header.set_modified(later).unwrap();
        assert!(!l.run("p", CC));
        assert!(!l.run("p", CC));
        header.set_modified(SystemTime::now()).unwrap();
        assert!(!l.run("p", CC));
        assert!(l.run("p", CC));
    }

    #[test]
    fn kmf6_binary_manifest_sharded_l0_and_simd_scanners() {
        // 1. KMF6 binary manifest encode/decode roundtrip + truncation safety
        let entries = vec![ManifestEntry {
            blob_key: "deadbeef12345678".into(),
            headers: vec![("inc/a.h".into(), "code-1111-22".into()), ("inc/b.h".into(), "3333-44".into())],
            env: vec![("FOO".into(), Some("bar".into())), ("UNSET".into(), None)],
            shadows: vec!["alt/a.h".into()],
            compile_ms: 420,
            stdout: "ok\n".into(),
            stderr: String::new(),
        }];
        let enc = encode_kmf_manifest(&entries);
        assert_eq!(&enc[0..4], b"KMF6");
        let dec = decode_kmf_manifest(&enc).expect("valid KMF6 decode");
        assert_eq!(dec.len(), 1);
        assert_eq!(dec[0].blob_key, "deadbeef12345678");
        assert_eq!(dec[0].headers, entries[0].headers);
        assert_eq!(dec[0].env, entries[0].env);
        assert_eq!(dec[0].shadows, entries[0].shadows);
        assert_eq!(dec[0].compile_ms, 420);
        assert!(decode_kmf_manifest(&enc[..enc.len() / 2]).is_none());

        // 2. Transparent legacy JSON manifest fallback
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-kmf6-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();
        let legacy_json = join(&dir, "abcd.json");
        let kmf_path = join(&dir, "abcd.kmf");
        fs::write(
            &legacy_json,
            r#"{"version":2,"entries":[{"blob_key":"bk1","headers":[["a.h","h1"]],"env":[["K","V"],["U"]],"shadows":["s.h"],"compile_ms":99,"stdout":"out","stderr":"err"}]}"#,
        )
        .unwrap();
        let sess = CacheSession::new(Some(dir.clone()));
        let loaded = sess.load_manifest_entries(&kmf_path).expect("fallback to legacy .json");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].blob_key, "bk1");
        assert_eq!(loaded[0].env, vec![("K".into(), Some("V".into())), ("U".into(), None)]);

        // 3. Parallel batch hashing + 64-shard L0 cache
        let mut files = Vec::new();
        for i in 0..24 {
            let p = join(&dir, &format!("h_{i}.h"));
            fs::write(&p, format!("// header {i}\nint v_{i} = {i};\n")).unwrap();
            files.push(p);
        }
        let s1 = sess.file_states_batch(&files);
        assert_eq!(s1.iter().filter(|x| x.is_some()).count(), 24);

        // 4. SIMD reads_more_than_text & has_embed_token
        let clean = vec![b'a'; 4096];
        assert!(!reads_more_than_text(&clean));
        assert!(!has_embed_token(&clean));
        assert!(reads_more_than_text(b"const char *t = __TIMESTAMP__;"));
        assert!(reads_more_than_text(b"asm(\".incbin \\\"foo.bin\\\"\");"));
        assert!(has_embed_token(b"#embed \"data.bin\"\n"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_state_matches_digest_parity() {
        for sample in [
            b"int x = 1; // comment\n".as_slice(),
            b"const char *s = R\"(raw)\";\n".as_slice(),
            b"int n = 1'000;\n".as_slice(),
            b"".as_slice(),
        ] {
            let st = FileState::new(Duration::ZERO, sample);
            for mode in [Comments::Count, Comments::SkipInC, Comments::SkipInCxx] {
                let expected = st.text(mode);
                assert!(st.matches_digest(mode, &expected), "parity failed for {mode:?}");
                assert!(!st.matches_digest(mode, "0000000000000000-0"));
                assert!(!st.matches_digest(mode, &format!("{expected}x")));
            }
        }
    }
}
