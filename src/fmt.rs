//! Zero-dependency, zero-config opinionated polyglot formatter for Kaon build files AND C/C++/ObjC/Headers.
//!
//! Supported files:
//! - Build files: `kaon.build`, `kaon.options`
//! - C/C++/ObjC: `.c`, `.cc`, `.cpp`, `.cxx`, `.h`, `.hpp`, `.hh`, `.hxx`, `.ixx`, `.cppm`, `.m`, `.mm`
//!
//! One style, without options:
//! - 2-space indentation, flat namespaces, outdented access/switch labels
//! - Knuth-Plass line-breaking (100-col target, quadratic raggedness balance, semantic precedence &
//!   nesting-depth penalties, orphan avoidance, rhythm alignment)
//! - Universal commutativity-preserving `#include` topological sort (quoted `"..."` then angled `<...>`,
//!   case-insensitive with byte tie-break, deduplicated): zero hardcoded header lists — discovers
//!   preprocessor macro def/use dependencies automatically, pins TU main header first, and verifies
//!   non-standalone type dependencies via KCAS-cached speculative Clang preamble checks + learned edges
//! - Literals, comments and lines continued with `\` stay as they are, and so does everything between
//!   `// clang-format off` and `// clang-format on`
//!
//! Only whitespace between tokens and the order of includes may change. This is checked for every file: if
//! the tokens of the result differ, or formatting it again would change it, the text is returned as it was.

use crate::paint;
use crate::parse;
use crate::util::{absolute, is_dir, is_file, join, slashes, write_if_changed};
use std::borrow::Cow;

pub fn is_build_file(path: &str) -> bool {
    let name = slashes(path);
    let base = name.rsplit('/').next().unwrap_or(&name);
    matches!(base, "kaon.build" | "kaon.options" | "meson.build" | "meson.options" | "meson_options.txt")
}

pub fn is_cpp_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hh", ".hpp", ".hxx", ".h++", ".ixx", ".cppm",
        ".m", ".mm", ".inl", ".tpp",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

const INDENT: &str = "  ";
const MAX_COL: usize = 100;
/// How often the result is formatted again until nothing changes anymore.
const MAX_PASSES: usize = 8;

// ---------------------------------------------------------------------------
// Tokens, shared by both formatters
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Space,
    Newline,
    /// A backslash and the line end after it.
    Splice,
    LineComment,
    BlockComment,
    /// String or character literal.
    Str,
    /// `R"(...)"`, or `'''...'''` in build files.
    Raw,
    Num,
    Ident,
    Punct,
}

/// `start..end` are bytes of the whole text; a token may span lines.
#[derive(Clone, Copy, Debug)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

/// The part of a token that is on one line, with the space that goes before it.
#[derive(Clone, Copy, Debug)]
struct Piece<'a> {
    kind: Kind,
    text: &'a str,
    sp: &'a str,
}

impl Piece<'_> {
    fn is(&self, punct: &str) -> bool {
        self.kind == Kind::Punct && self.text == punct
    }
    fn is_word(&self, words: &[&str]) -> bool {
        self.kind == Kind::Ident && words.contains(&self.text)
    }
    fn is_comment(&self) -> bool {
        matches!(self.kind, Kind::LineComment | Kind::BlockComment)
    }
    fn closes(&self) -> bool {
        self.is(")") || self.is("]") || self.is("}")
    }
}

fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)
}

fn trim_blanks_end(s: &str) -> &str {
    s.trim_end_matches(|c: char| c.is_ascii() && is_blank(c as u8))
}

fn trim_blanks(s: &str) -> &str {
    trim_blanks_end(s).trim_start_matches(|c: char| c.is_ascii() && is_blank(c as u8))
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// Length of a line continuation at `i`, or 0. Like GCC and Clang, this allows blanks after the backslash.
fn splice_len(b: &[u8], i: usize) -> usize {
    if b.get(i) != Some(&b'\\') {
        return 0;
    }
    let mut j = i + 1;
    while j < b.len() && is_blank(b[j]) {
        j += 1;
    }
    if b.get(j) == Some(&b'\n') { j + 1 - i } else { 0 }
}

/// End of the quoted literal that starts at `i`. One that isn't terminated ends with its line.
fn quoted_end(b: &[u8], i: usize) -> usize {
    let q = b[i];
    let mut j = i + 1;
    while j < b.len() && b[j] != b'\n' {
        if b[j] == b'\\' {
            j += splice_len(b, j).max(2);
        } else if b[j] == q {
            return j + 1;
        } else {
            j += 1;
        }
    }
    j.min(b.len())
}

/// End of the raw string whose `"` is at `q`.
fn raw_end(s: &str, q: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut j = q + 1;
    while j < b.len() && b[j] != b'(' {
        if j - q > 16 || matches!(b[j], b')' | b'\\' | b'"' | b'\n') || is_blank(b[j]) {
            return None;
        }
        j += 1;
    }
    if j >= b.len() {
        return None;
    }
    let end = format!("){}\"", &s[q + 1..j]);
    Some(s[j..].find(&end).map_or(b.len(), |at| j + at + end.len()))
}

const OPS: &[&str] = &[
    "<=>", "<<=", ">>=", "...", "->*", "::", "->", "&&", "||", "<<", ">>", "==", "!=", "<=", ">=", "+=", "-=", "*=",
    "/=", "%=", "^=", "|=", "&=", "++", "--", "##", ".*",
];

/// Splits C, C++ or Objective-C into tokens, and also finds where preprocessor directives start and end.
fn lex_cpp(s: &str) -> (Vec<Tok>, Vec<(usize, usize)>) {
    let b = s.as_bytes();
    let mut toks: Vec<Tok> = Vec::new();
    let mut directives = Vec::new();
    let mut directive: Option<usize> = None;
    // Tokens of the directive after its `#`, and whether `<` starts the name of a header.
    let mut words = 0usize;
    let mut header = false;
    let mut line_start = true;
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let kind = if c == b'\n' {
            i += 1;
            Kind::Newline
        } else if is_blank(c) {
            while i < b.len() && is_blank(b[i]) {
                i += 1;
            }
            Kind::Space
        } else if splice_len(b, i) > 0 {
            i += splice_len(b, i);
            Kind::Splice
        } else if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += splice_len(b, i).max(1);
            }
            Kind::LineComment
        } else if b[i..].starts_with(b"/*") {
            i = s[i + 2..].find("*/").map_or(b.len(), |at| i + 2 + at + 2);
            Kind::BlockComment
        } else if c == b'"' || c == b'\'' {
            i = quoted_end(b, i);
            Kind::Str
        } else if header && c == b'<' && b[i..].iter().take_while(|&&x| x != b'\n').any(|&x| x == b'>') {
            while b[i] != b'>' {
                i += 1;
            }
            i += 1;
            Kind::Str
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            i += 1;
            while i < b.len() {
                let signed = matches!(b[i], b'+' | b'-') && matches!(b[i - 1], b'e' | b'E' | b'p' | b'P');
                let separator = b[i] == b'\'' && b.get(i + 1).is_some_and(|x| x.is_ascii_alphanumeric());
                if !(is_word_byte(b[i]) || b[i] == b'.' || signed || separator) {
                    break;
                }
                i += 1;
            }
            Kind::Num
        } else if is_word_byte(c) {
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            let raw = b.get(i) == Some(&b'"') && matches!(&s[start..i], "R" | "LR" | "uR" | "UR" | "u8R");
            match if raw { raw_end(s, i) } else { None } {
                Some(end) => {
                    i = end;
                    Kind::Raw
                }
                None => Kind::Ident,
            }
        } else {
            i += OPS.iter().find(|op| b[i..].starts_with(op.as_bytes())).map_or(1, |op| op.len());
            Kind::Punct
        };
        match kind {
            Kind::Newline => {
                if let Some(at) = directive.take() {
                    directives.push((at, start));
                }
                line_start = true;
                header = false;
            }
            Kind::Space | Kind::Splice | Kind::BlockComment => {}
            _ => {
                if directive.is_some() {
                    words += 1;
                    header = words == 1 && matches!(&s[start..i], "include" | "include_next" | "import" | "embed");
                } else if line_start && (c == b'#' || b[start..].starts_with(b"%:")) {
                    directive = Some(start);
                    words = 0;
                }
                line_start = false;
            }
        }
        toks.push(Tok { kind, start, end: i });
    }
    if let Some(at) = directive {
        directives.push((at, b.len()));
    }
    (toks, directives)
}

/// Splits a build file into tokens. It was parsed before, so that its strings are known to end.
fn lex_build(s: &str) -> Vec<Tok> {
    let b = s.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let kind = if b[i] == b'\n' {
            i += 1;
            Kind::Newline
        } else if is_blank(b[i]) {
            while i < b.len() && is_blank(b[i]) {
                i += 1;
            }
            Kind::Space
        } else if b[i] == b'#' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Kind::LineComment
        } else if b[i..].starts_with(b"'''") {
            i = s[i + 3..].find("'''").map_or(b.len(), |at| i + 3 + at + 3);
            Kind::Raw
        } else if b[i] == b'\'' {
            i = quoted_end(b, i);
            Kind::Str
        } else if is_word_byte(b[i]) {
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            Kind::Ident
        } else {
            i += if b.get(i + 1) == Some(&b'=') && b"+=!<>".contains(&b[i]) { 2 } else { 1 };
            Kind::Punct
        };
        toks.push(Tok { kind, start, end: i });
    }
    toks
}

/// A line without its end, and the tokens that start on it.
struct Line {
    start: usize,
    end: usize,
    toks: std::ops::Range<usize>,
    /// The token from an earlier line that this one starts in.
    inside: Option<Kind>,
}

fn split_lines(text: &str, toks: &[Tok]) -> Vec<Line> {
    let mut lines = Vec::new();
    let (mut start, mut at) = (0, 0);
    while start < text.len() {
        let end = text[start..].find('\n').map_or(text.len(), |n| start + n);
        let first = at;
        while at < toks.len() && toks[at].start < end {
            at += 1;
        }
        let toks_here = first..at;
        // The line end is a token of its own, unless it is part of another one.
        if at < toks.len() && toks[at].start == end {
            at += 1;
        }
        let inside = first.checked_sub(1).map(|p| toks[p]).filter(|t| t.end > start).map(|t| t.kind);
        lines.push(Line { start, end, toks: toks_here, inside });
        start = end + 1;
    }
    lines
}

/// The tokens of a line without spaces. `sp` is the space that was there.
fn pieces<'a>(text: &'a str, toks: &[Tok], line: &Line) -> Vec<Piece<'a>> {
    let mut out: Vec<Piece<'a>> = Vec::with_capacity(line.toks.len());
    let mut sp = "";
    for t in &toks[line.toks.clone()] {
        let part = &text[t.start..t.end.min(line.end)];
        if t.kind == Kind::Space {
            sp = part;
        } else {
            out.push(Piece { kind: t.kind, text: part, sp: std::mem::take(&mut sp) });
        }
    }
    out
}

fn join_pieces(level: usize, toks: &[Piece]) -> String {
    let mut out = INDENT.repeat(level);
    for (k, t) in toks.iter().enumerate() {
        if k > 0 {
            out.push_str(t.sp);
        }
        out.push_str(t.text);
    }
    out
}

/// With LF line ends, and one after the last line.
fn with_lf(src: &str) -> String {
    let mut out = String::with_capacity(src.len() + 1);
    for l in src.lines() {
        out.push_str(l.strip_suffix('\r').unwrap_or(l));
        out.push('\n');
    }
    out
}

fn end_with_one_newline(out: &mut String) {
    while out.ends_with("\n\n") {
        out.pop();
    }
    if out == "\n" {
        out.clear();
    }
}

/// A place where a line may be broken: before token `at`, which then is on `level`.
struct Break {
    at: usize,
    level: usize,
    depth: usize,
    penalty: u64,
}

/// Solves global minimum-demerit line breaking via Knuth-Plass dynamic programming: quadratic raggedness
/// balance, overflow avoidance, the penalties of the breaks, a bonus for breaks on the same depth, and
/// avoidance of short last lines. Gives the ranges of tokens for each line.
fn knuth_plass(toks: &[Piece], breaks: &[Break]) -> Vec<(usize, usize)> {
    let n = toks.len();
    // Width of the tokens before each one, with the spaces between them.
    let mut before = vec![0usize; n + 1];
    for (k, t) in toks.iter().enumerate() {
        let sp = if k > 0 { t.sp.len() } else { 0 };
        before[k + 1] = before[k] + sp + t.text.chars().count();
    }
    let width = |j: usize, i: usize| before[i] - before[j] - if j > 0 { toks[j].sp.len() } else { 0 };

    // breaks[0] is the start of the line; the end is added as the last one.
    const INF: u64 = u64::MAX / 4;
    let m = breaks.len();
    let mut cost = vec![INF; m + 1];
    let mut from = vec![0usize; m + 1];
    cost[0] = 0;
    for i in 1..=m {
        let last = i == m;
        let end = if last { n } else { breaks[i].at };
        for j in (0..i).rev() {
            let chars = width(breaks[j].at, end);
            let w = breaks[j].level * INDENT.len() + chars;
            if w > MAX_COL + 40 && cost[i] < INF {
                break;
            }
            let over = w.saturating_sub(MAX_COL) as u64;
            let mut c = if over > 0 { over * over * 120 + 8_000 } else { 0 };
            if last {
                if j > 0 && chars < 10 {
                    c += 320;
                }
            } else {
                let slack = MAX_COL.saturating_sub(w) as u64;
                let same_depth = j > 0 && breaks[j].depth == breaks[i].depth;
                c += slack * slack / 14 + breaks[i].penalty.saturating_sub(if same_depth { 15 } else { 0 });
            }
            let c = cost[j].saturating_add(c);
            if c < cost[i] {
                cost[i] = c;
                from[i] = j;
            }
        }
    }
    let mut spans = Vec::new();
    let mut i = m;
    while i > 0 {
        let j = from[i];
        spans.push((breaks[j].at, if i == m { n } else { breaks[i].at }));
        i = j;
    }
    spans.reverse();
    spans
}

// ---------------------------------------------------------------------------
// Kaon / Meson Build File Formatter
// ---------------------------------------------------------------------------

/// Formats a Kaon/Meson build or options source string cleanly (2-space indentation, normalized
/// keyword spacing, preserved comments, single trailing newline). Validates syntax first.
pub fn format_source(src: &str) -> Result<String, String> {
    parse::parse(src).map_err(|e| format!("line {}: {}", e.line, e.msg))?;
    let mut cur = with_lf(src);
    let before = build_signature(&cur);
    for _ in 0..MAX_PASSES {
        let next = build_pass(&cur);
        if next == cur {
            return Ok(if build_signature(&cur) == before { cur } else { src.to_string() });
        }
        cur = next;
    }
    Ok(src.to_string())
}

/// The tokens of a build file, with the line ends that count.
fn build_signature(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut depth = 0usize;
    for t in lex_build(text) {
        let s = &text[t.start..t.end];
        match t.kind {
            Kind::Space => {}
            Kind::Newline => {
                if depth == 0 && out.last().is_some_and(|l| l != "\n") {
                    out.push("\n".into());
                }
            }
            Kind::LineComment => out.push(trim_blanks_end(s).into()),
            _ => {
                if t.kind == Kind::Punct {
                    match s {
                        "(" | "[" | "{" => depth += 1,
                        ")" | "]" | "}" => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                }
                out.push(s.into());
            }
        }
    }
    out
}

#[derive(Clone, Default)]
struct BuildState {
    block: usize,
    depth: usize,
}

impl BuildState {
    fn level(&self, toks: &[Piece]) -> usize {
        let closes = toks.iter().take_while(|t| t.closes()).count();
        let dedent = self.depth == 0 && toks[0].is_word(&["endif", "endforeach", "else", "elif"]);
        self.block.saturating_sub(usize::from(dedent)) + self.depth.saturating_sub(closes)
    }

    fn advance(&mut self, toks: &[Piece]) {
        let Some(first) = toks.first() else { return };
        if self.depth == 0 {
            if first.is_word(&["endif", "endforeach", "else", "elif"]) {
                self.block = self.block.saturating_sub(1);
            }
            if first.is_word(&["if", "elif", "else", "foreach"]) {
                self.block += 1;
            }
        }
        for t in toks {
            self.step(t);
        }
    }

    fn step(&mut self, t: &Piece) {
        if t.is("(") || t.is("[") || t.is("{") {
            self.depth += 1;
        } else if t.closes() {
            self.depth = self.depth.saturating_sub(1);
        }
    }
}

fn build_pass(text: &str) -> String {
    let toks = lex_build(text);
    let mut out = String::with_capacity(text.len() + 32);
    let mut st = BuildState::default();
    let mut prev_blank = true;
    for line in split_lines(text, &toks) {
        let mut here = pieces(text, &toks, &line);
        if line.inside.is_some() {
            out.push_str(&text[line.start..line.end]);
            out.push('\n');
            // Not advance(): what is after a string is never the start of a statement.
            here.iter().for_each(|t| st.step(t));
            prev_blank = false;
            continue;
        }
        if here.is_empty() {
            if !prev_blank {
                out.push('\n');
            }
            prev_blank = true;
            continue;
        }
        prev_blank = false;

        for k in 1..here.len() {
            let (prev, cur) = (here[k - 1], here[k]);
            let next_is_close = here.get(k + 1).is_some_and(|t| t.sp.is_empty());
            if cur.is(":") && next_is_close {
                here[k].sp = "";
            } else if cur.sp.is_empty() && (prev.is(":") || (prev.is(",") && !cur.closes())) {
                here[k].sp = " ";
            }
        }
        let crosses = toks[line.toks.clone()].last().is_some_and(|t| t.end > line.end);
        let level = st.level(&here);
        let whole = join_pieces(level, &here);
        let fits = whole.chars().count() <= MAX_COL;
        if fits || crosses || here.iter().any(|t| matches!(t.kind, Kind::LineComment | Kind::Raw)) {
            out.push_str(if crosses { &whole } else { trim_blanks_end(&whole) });
            out.push('\n');
            st.advance(&here);
            continue;
        }
        // Line ends only don't count inside of brackets.
        let mut breaks = vec![Break { at: 0, level, depth: st.depth, penalty: 0 }];
        let mut sim = st.clone();
        for k in 1..here.len() {
            if k == 1 {
                sim.advance(&here[..1]);
            } else {
                sim.step(&here[k - 1]);
            }
            if sim.depth > 0 && here[k - 1].is(",") && !here[k].closes() {
                breaks.push(Break { at: k, level: sim.level(&here[k..]), depth: sim.depth, penalty: 35 });
            }
        }
        for (n, (j, i)) in knuth_plass(&here, &breaks).into_iter().enumerate() {
            out.push_str(&join_pieces(st.level(&here[j..i]), &here[j..i]));
            out.push('\n');
            if n == 0 {
                st.advance(&here[j..i]);
            } else {
                here[j..i].iter().for_each(|t| st.step(t));
            }
        }
    }
    end_with_one_newline(&mut out);
    out
}

// ---------------------------------------------------------------------------
// C / C++ / ObjC / Header Formatter
// ---------------------------------------------------------------------------

/// Formats C/C++/ObjC source or header text in Kaon's single canonical style. See the top of this file for
/// what may change; if anything else did, the text is returned as it was.
pub fn format_cpp(src: &str) -> String {
    format_cpp_with(src, true)
}

/// Whether the includes of a file are sorted: not if the nearest `.clang-format` says `SortIncludes: Never`, or `false`.
pub fn sorts_includes(path: &str) -> bool {
    let path = absolute(path);
    let mut dir = std::path::Path::new(&path).parent();
    while let Some(d) = dir {
        for name in [".clang-format", "_clang-format"] {
            if let Ok(text) = std::fs::read_to_string(d.join(name)) {
                return !turns_sorting_off(&text);
            }
        }
        dir = d.parent();
    }
    true
}

fn turns_sorting_off(clang_format: &str) -> bool {
    let is_off = |v: &str| matches!(v.trim().trim_matches(['"', '\'']), "Never" | "false");
    let mut lines = clang_format.lines().map(|l| l.split('#').next().unwrap_or(l)).peekable();
    while let Some(l) = lines.next() {
        let Some(value) = l.strip_prefix("SortIncludes:") else { continue };
        if is_off(value) {
            return true;
        }
        // Since Clang 21 it has settings of its own: `Enabled: false`.
        while let Some(l) = lines.next_if(|l| l.starts_with([' ', '\t'])) {
            if l.trim().strip_prefix("Enabled:").is_some_and(is_off) {
                return true;
            }
        }
    }
    false
}

/// Without sorting, all includes stay in their order, also those that are there twice.
pub fn format_cpp_with(src: &str, sort: bool) -> String {
    format_cpp_for_file_with(None, src, sort)
}

/// Formats a C/C++ file on disk with full file-aware include resolution, TU main-header pinning,
/// static preprocessor commutativity graph, and KCAS-cached speculative Clang preamble verification.
pub fn format_cpp_for_file(file_path: &str, src: &str) -> String {
    format_cpp_for_file_with(Some(file_path), src, sorts_includes(file_path))
}

pub fn format_cpp_for_file_with(file_path: Option<&str>, src: &str, sort: bool) -> String {
    let sort_inc = |text: &str| if sort { sort_includes_for_file(file_path, text) } else { text.to_string() };
    let (bom, body) = match src.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", src),
    };
    let sorted = sort_inc(&with_lf(body));
    let before = cpp_signature(&sorted);
    let mut cur = reflow_overwrapped_cpp(&sorted);
    for _ in 0..MAX_PASSES {
        let next = sort_inc(&cpp_pass(&cur));
        if next == cur {
            let aligned = align_enum_assignments(&cur);
            return if cpp_signature(&aligned) == before {
                format!("{bom}{aligned}")
            } else if cpp_signature(&cur) == before {
                format!("{bom}{cur}")
            } else {
                src.to_string()
            };
        }
        cur = next;
    }
    src.to_string()
}

/// Safely unwraps over-wrapped parenthesized call/condition statements onto a single logical line
/// when they contain no inline `//` comments, block comments, raw strings, or preprocessor lines
/// and fit cleanly within `MAX_COL` (so Knuth–Plass DP can re-break only what genuinely needs it).
fn reflow_overwrapped_cpp(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::with_capacity(text.len() + 32);
    let mut i = 0;
    while i < lines.len() {
        let first = lines[i];
        let trimmed = first.trim();
        let has_unsafe = |s: &str| {
            s.contains("//")
                || s.contains("/*")
                || s.contains("*/")
                || s.contains("R\"")
                || s.trim_start().starts_with('#')
                || s.ends_with('\\')
        };
        if !trimmed.is_empty() && !has_unsafe(first) && !trimmed.contains('{') && !trimmed.contains('}') {
            let delta = paren_balance(trimmed);
            if delta > 0 {
                let indent_len = first.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
                let mut bal = delta;
                let mut j = i + 1;
                let mut joined = first.trim_end().to_string();
                let mut ok = true;
                while j < lines.len() && bal > 0 && j - i <= 6 {
                    let nxt = lines[j];
                    let nt = nxt.trim();
                    if nt.is_empty() || has_unsafe(nxt) || nt.contains('{') || nt.contains('}') {
                        ok = false;
                        break;
                    }
                    if !joined.ends_with('(') && !nt.starts_with(')') && !nt.starts_with(',') {
                        joined.push(' ');
                    }
                    joined.push_str(nt);
                    bal += paren_balance(nt);
                    j += 1;
                }
                if ok
                    && bal == 0
                    && j > i + 1
                    && joined.trim_end().ends_with(';')
                    && joined.chars().count() <= MAX_COL
                    && indent_len < MAX_COL
                {
                    out.push_str(&joined);
                    out.push('\n');
                    i = j;
                    continue;
                }
            }
        }
        out.push_str(first);
        out.push('\n');
        i += 1;
    }
    if !text.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

fn paren_balance(s: &str) -> i32 {
    let mut bal = 0i32;
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' => bal += 1,
            b')' => bal -= 1,
            _ => {}
        }
        i += 1;
    }
    bal
}

/// Bounded elastic column alignment for consecutive `IDENT = VALUE,` enum/enumerator lines.
/// Preserves exact C++ token equivalence (`cpp_signature`) and strict idempotency.
fn align_enum_assignments(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;

    fn parse_enum_eq(line: &str) -> Option<(&str, &str, &str)> {
        let indent_n = line.bytes().take_while(|&b| b == b' ').count();
        let rest = &line[indent_n..];
        if rest.is_empty() || rest.starts_with("//") || rest.starts_with('#') || rest.contains("/*") {
            return None;
        }
        let eq = rest.find(" = ")?;
        let lhs = rest[..eq].trim_end();
        let rhs = &rest[eq + 3..];
        if lhs.is_empty()
            || lhs.len() > 36
            || !lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !lhs.as_bytes()[0].is_ascii_alphabetic() && lhs.as_bytes()[0] != b'_'
        {
            return None;
        }
        if !rhs.trim_end().ends_with(',') {
            return None;
        }
        Some((&line[..indent_n], lhs, rhs))
    }

    while i < lines.len() {
        if let Some((indent, _, _)) = parse_enum_eq(lines[i]) {
            let mut j = i;
            let mut parsed = Vec::new();
            while j < lines.len() {
                if let Some((ind, lhs, rhs)) = parse_enum_eq(lines[j]) {
                    if ind == indent {
                        parsed.push((ind, lhs, rhs));
                        j += 1;
                        continue;
                    }
                }
                break;
            }
            if parsed.len() >= 2 {
                let min_w = parsed.iter().map(|p| p.1.len()).min().unwrap_or(0);
                let max_w = parsed.iter().map(|p| p.1.len()).max().unwrap_or(0);
                if max_w > min_w && max_w - min_w <= 20 {
                    for (ind, lhs, rhs) in parsed {
                        let pad = " ".repeat(max_w - lhs.len());
                        out.push(format!("{ind}{lhs}{pad} = {rhs}"));
                    }
                    i = j;
                    continue;
                }
            }
        }
        out.push(lines[i].to_string());
        i += 1;
    }

    let mut joined = out.join("\n");
    if text.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// All that has a meaning for the compiler, and the comments. Two texts with the same are the same program.
fn cpp_signature(text: &str) -> Vec<(Kind, Cow<'_, str>)> {
    let (toks, directives) = lex_cpp(text);
    let mut directives = directives.into_iter().peekable();
    let mut out = Vec::with_capacity(toks.len() / 2);
    let mut skip_to = 0;
    for t in toks {
        if t.start < skip_to {
            continue;
        }
        if directives.peek().is_some_and(|d| d.0 == t.start) {
            // In these the whitespace counts too, as between the name and the parameters of a macro.
            let (start, end) = directives.next().unwrap();
            out.push((Kind::Newline, normalize_directive(&text[start..end]).into()));
            skip_to = end;
            continue;
        }
        let s = &text[t.start..t.end];
        let s: Cow<str> = match t.kind {
            Kind::Space | Kind::Newline => continue,
            Kind::BlockComment => s.split('\n').map(trim_blanks).collect::<Vec<_>>().join("\n").into(),
            Kind::Raw | Kind::Splice => s.into(),
            _ => trim_blanks_end(s).into(),
        };
        out.push((t.kind, s));
    }
    out
}

/// `#   include` -> `#include`, and the rest as it is.
fn normalize_directive(s: &str) -> String {
    let s = trim_blanks(s);
    match s.strip_prefix('#') {
        Some(rest) => format!("#{}", trim_blanks(rest)),
        None => s.to_string(),
    }
}

/// What is known about the lines of a C++ file.
struct CppLines {
    toks: Vec<Tok>,
    lines: Vec<Line>,
    directive: Vec<bool>,
    /// Between `clang-format off` and `on`.
    off: Vec<bool>,
}

impl CppLines {
    fn new(text: &str) -> Self {
        let (toks, directives) = lex_cpp(text);
        let lines = split_lines(text, &toks);
        let mut directive = vec![false; lines.len()];
        let mut off = vec![false; lines.len()];
        let mut d = 0;
        let mut is_off = false;
        for (n, l) in lines.iter().enumerate() {
            while d < directives.len() && directives[d].1 < l.start {
                d += 1;
            }
            directive[n] = directives.get(d).is_some_and(|d| d.0 < l.end.max(l.start + 1) && d.1 >= l.start);
            let mut turned_on = false;
            for t in &toks[l.toks.clone()] {
                if !matches!(t.kind, Kind::LineComment | Kind::BlockComment) {
                    continue;
                }
                let inner = text[t.start..t.end].trim_matches(|c: char| matches!(c, '/' | '*') || c.is_whitespace());
                match inner.strip_prefix("clang-format ").map(|r| r.split([':', ' ']).next().unwrap_or(r)) {
                    Some("off") => is_off = true,
                    Some("on") => {
                        turned_on = is_off;
                        is_off = false;
                    }
                    _ => {}
                }
            }
            // The line of the comment itself is left alone as well.
            off[n] = is_off || turned_on;
        }
        Self { toks, lines, directive, off }
    }

    fn last_tok(&self, n: usize) -> Option<&Tok> {
        self.toks[self.lines[n].toks.clone()].last()
    }

    /// Whether this line goes on in the next one: in a comment or literal, or after a backslash.
    fn crosses(&self, n: usize) -> bool {
        self.last_tok(n).is_some_and(|t| t.end > self.lines[n].end)
    }

    fn after_splice(&self, n: usize) -> bool {
        let l = &self.lines[n];
        l.toks.start.checked_sub(1).is_some_and(|p| self.toks[p].kind == Kind::Splice && self.toks[p].end == l.start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BraceKind {
    Normal,
    Namespace,
    Switch,
    Class,
    /// Values or enumerators: a comma doesn't mean that the statement goes on.
    List,
}

/// What the indentation of the next line depends on.
#[derive(Clone, Default)]
struct CppState {
    braces: Vec<BraceKind>,
    parens: usize,
    /// For a `{` that is still to come.
    pending: Option<BraceKind>,
    /// The last token, if nothing separates it from the next line. "0" for literals.
    prev: Option<String>,
}

impl CppState {
    /// The level that a line with these tokens gets.
    fn level(&self, toks: &[Piece]) -> usize {
        let (mut braces, mut parens) = (self.braces.len(), self.parens);
        for t in toks.iter().take_while(|t| t.closes()) {
            if t.text == "}" {
                braces = braces.saturating_sub(1);
            } else {
                parens = parens.saturating_sub(1);
            }
        }
        let level = self.braces[..braces].iter().filter(|&&k| k != BraceKind::Namespace).count() + parens;
        let colon = toks.get(1).is_some_and(|t| t.is(":"));
        let access = toks[0].is_word(&["public", "protected", "private"]) && colon;
        let label = toks[0].is_word(&["case"]) || (toks[0].is_word(&["default"]) && colon);
        let inner = self.braces[..braces].last();
        if (access && inner == Some(&BraceKind::Class)) || (label && inner == Some(&BraceKind::Switch)) {
            level.saturating_sub(1)
        } else if self.parens == 0 && !toks[0].closes() && !access && !label && self.continues(toks) {
            level + 2
        } else {
            level
        }
    }

    /// Whether these tokens go on with the statement of the line before, seen outside of parentheses.
    fn continues(&self, toks: &[Piece]) -> bool {
        let Some(prev) = self.prev.as_deref() else { return false };
        if matches!(prev, ";" | "{" | "}") || toks[0].is_comment() {
            return false;
        }
        let cur = toks[0].text;
        let spaced = toks.get(1).is_some_and(|t| !t.sp.is_empty());
        let starts = match toks[0].kind {
            Kind::Punct => {
                matches!(cur, "&&" | "||" | "<<" | ">>" | "->" | "." | "==" | "!=" | "<=" | ">=" | "<=>")
                    || (spaced && matches!(cur, "?" | ":" | "+" | "-"))
            }
            _ => toks[0].is_word(&["requires"]),
        };
        starts
            || prev.ends_with('=')
            || (prev == "," && self.braces.last() != Some(&BraceKind::List))
            || matches!(prev, "&&" | "||" | "<<" | ">>" | "+" | "-" | "?")
    }

    fn advance(&mut self, toks: &[Piece]) {
        self.expect_scope(toks);
        for t in toks {
            self.step(t);
        }
    }

    /// Finds out what a `{` on this or one of the next lines is for.
    fn expect_scope(&mut self, toks: &[Piece]) {
        let Some(first) = toks.first() else { return };
        let ends = toks.last().is_some_and(|t| t.is(";"));
        let has = |words: &[&str]| toks.iter().any(|t| t.is_word(words));
        let kind = if first.is_word(&["namespace"]) || (first.is_word(&["inline"]) && has(&["namespace"])) {
            (!toks.iter().any(|t| t.is("="))).then_some(BraceKind::Namespace)
        } else if first.is_word(&["switch"]) {
            Some(BraceKind::Switch)
        } else if first.is_word(&["enum"]) {
            Some(BraceKind::List)
        } else if first.is_word(&["class", "struct", "union"])
            || (first.is_word(&["template"]) && toks.iter().any(|t| t.is_word(&["class", "struct"]) && !t.sp.is_empty()))
        {
            (!ends).then_some(BraceKind::Class)
        } else {
            None
        };
        if kind.is_some() {
            self.pending = kind;
        }
    }

    fn step(&mut self, t: &Piece) {
        if t.is_comment() || t.kind == Kind::Splice {
            return;
        }
        if t.kind == Kind::Punct {
            match t.text {
                "{" => {
                    let list = matches!(self.prev.as_deref(), Some("=" | "," | "(" | "{" | "[" | "return"));
                    let kind = self.pending.take();
                    self.braces.push(kind.unwrap_or(if list { BraceKind::List } else { BraceKind::Normal }));
                }
                "}" => {
                    self.braces.pop();
                    self.pending = None;
                }
                ";" => self.pending = None,
                "(" | "[" => self.parens += 1,
                ")" | "]" => self.parens = self.parens.saturating_sub(1),
                _ => {}
            }
        }
        let text = if matches!(t.kind, Kind::Punct | Kind::Ident) { t.text } else { "0" };
        self.prev = Some(text.to_string());
    }
}

/// Decides on the space between the tokens of a line: one or none.
fn space_cpp(toks: &mut [Piece]) {
    let header = toks[0].is_word(&["class", "struct", "union", "enum", "namespace"]);
    for k in 1..toks.len() {
        let (prev, cur) = (toks[k - 1], toks[k]);
        let wanted = !cur.sp.is_empty()
            || (cur.is("(") && prev.is_word(&["if", "for", "while", "switch", "catch"]))
            || (cur.is("{")
                && (prev.is(")")
                    || prev.is("]")
                    || prev.is_word(&["else", "try", "do"])
                    || (header && prev.kind == Kind::Ident)))
            || (prev.is(",") && !cur.closes() && !cur.text.starts_with('>'))
            || (prev.is(";") && !cur.is(")") && !cur.is("}"));
        toks[k].sp = if wanted { " " } else { "" };
    }
    toks[0].sp = "";
}

fn cpp_pass(text: &str) -> String {
    let doc = CppLines::new(text);
    let mut out = String::with_capacity(text.len() + 64);
    let mut st = CppState::default();
    // The state at each `#if` that is open. All its branches start from there.
    let mut branches: Vec<CppState> = Vec::new();
    let mut prev_blank = true;
    // For the lines of a block comment: how far its first line was moved, and where to.
    let mut comment: Option<(isize, usize)> = None;
    let mut starred = false;

    for (n, line) in doc.lines.iter().enumerate() {
        let raw = &text[line.start..line.end];
        let mut toks = pieces(text, &doc.toks, line);
        let crosses = doc.crosses(n);
        let continued = line.inside.is_some() || doc.after_splice(n);

        if doc.directive[n] {
            let first = toks.first().filter(|t| !continued && t.is("#"));
            if first.is_some() {
                match toks.get(1).map(|t| t.text) {
                    Some("if" | "ifdef" | "ifndef") => branches.push(st.clone()),
                    Some("else" | "elif" | "elifdef" | "elifndef") => {
                        if let Some(s) = branches.last() {
                            st = s.clone();
                        }
                    }
                    Some("endif") => {
                        branches.pop();
                    }
                    _ => {}
                }
            }
            if first.is_some() && !crosses && !doc.off[n] {
                out.push_str(&normalize_directive(raw));
            } else {
                out.push_str(raw);
            }
            out.push('\n');
            st.prev = None;
            comment = None;
            prev_blank = false;
            continue;
        }

        let in_comment = line.inside == Some(Kind::BlockComment);
        let spliced = crosses && doc.last_tok(n).is_some_and(|t| t.kind != Kind::BlockComment && t.kind != Kind::Raw);
        if doc.off[n] || spliced || (continued && !in_comment) {
            out.push_str(raw);
            out.push('\n');
            st.advance(&toks);
            comment = None;
            prev_blank = false;
            continue;
        }

        if in_comment {
            let body = if crosses && !toks.is_empty() { raw } else { trim_blanks_end(raw) };
            let text = body.trim_start_matches([' ', '\t']);
            match comment {
                _ if text.is_empty() => {}
                // The end is aligned as well, if there were such lines before it.
                Some((_, col)) if text.starts_with('*') && (starred || !text.starts_with("*/")) => {
                    starred = true;
                    out.push_str(&" ".repeat(col + 1));
                    out.push_str(text);
                }
                Some((by, _)) if by < 0 => {
                    let have = body.len() - text.len();
                    out.push_str(&body[have.min(by.unsigned_abs())..]);
                }
                Some((by, _)) => {
                    out.push_str(&" ".repeat(by as usize));
                    out.push_str(body);
                }
                None => out.push_str(body),
            }
            out.push('\n');
            if !toks.is_empty() {
                st.advance(&toks);
                comment = None;
            }
            prev_blank = false;
            continue;
        }

        if toks.is_empty() {
            if !prev_blank {
                out.push('\n');
            }
            prev_blank = true;
            st.prev = None;
            continue;
        }
        prev_blank = false;

        space_cpp(&mut toks);
        let level = st.level(&toks);
        let old = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        let col = level * INDENT.len();
        comment = (crosses && toks.len() == 1).then_some((col as isize - old as isize, col));
        starred = false;

        for (j, i) in wrap_cpp(&st, &toks, crosses) {
            let part = &toks[j..i];
            let s = join_pieces(st.level(part), part);
            out.push_str(if crosses { &s } else { trim_blanks_end(&s) });
            out.push('\n');
            st.advance(part);
        }
    }
    end_with_one_newline(&mut out);
    out
}

/// Splits a line that is too long into ranges of tokens.
fn wrap_cpp(st: &CppState, toks: &[Piece], crosses: bool) -> Vec<(usize, usize)> {
    let whole = vec![(0, toks.len())];
    let level = st.level(toks);
    if crosses || join_pieces(level, toks).chars().count() <= MAX_COL {
        return whole;
    }
    // Imports have to stay on one line, and in inline assembly a line is a statement.
    let one_line = toks[0].is_comment()
        || toks[0].is_word(&["import", "module", "export"])
        || toks.iter().any(|t| {
            matches!(t.kind, Kind::LineComment | Kind::Raw) || t.is_word(&["asm", "_asm", "__asm", "__asm__"])
        });
    if one_line {
        return whole;
    }

    let nesting = |s: &CppState| s.parens + s.braces.len();
    let start = nesting(st);
    let mut breaks = vec![Break { at: 0, level, depth: start, penalty: 0 }];
    let mut sim = st.clone();
    sim.expect_scope(toks);
    for k in 1..toks.len() {
        sim.step(&toks[k - 1]);
        let (prev, cur) = (&toks[k - 1], &toks[k]);
        let (p, c) = (prev.text, cur.text);
        // Never before what attaches to the left, nor before what would start a directive.
        if cur.kind == Kind::Punct && matches!(c, "," | ";" | ")" | "]" | "::" | "++" | "--" | "#" | "##" | "%")
            || cur.is_word(&["import", "module", "export"])
        {
            continue;
        }
        // Outside of parentheses only where the next line is seen to go on with this one.
        let in_list = prev.is(",") && sim.braces.last() == Some(&BraceKind::List);
        if sim.parens == 0 && !in_list && !sim.continues(&toks[k..]) {
            continue;
        }
        let sp = !cur.sp.is_empty();
        let op = |ops: &[&str]| cur.kind == Kind::Punct && ops.contains(&c);
        let d = nesting(&sim).saturating_sub(start) as u64;
        let penalty = if prev.is(",") {
            35 + 45 * d
        } else if sp && op(&["||", "&&"]) {
            25 + 45 * d
        } else if sp && op(&["?", ":"]) {
            45 + 45 * d
        } else if sp && op(&["<<", ">>"]) {
            50 + 45 * d
        } else if op(&[".", "->"]) && (sp || prev.closes()) {
            55 + 45 * d
        } else if sp && cur.is_word(&["requires"]) {
            40 + 45 * d
        } else if prev.is("(") || prev.is("[") {
            65 + 45 * d
        } else if prev.kind == Kind::Punct
            && matches!(p, "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "|=" | "&=" | "^=" | "<<=" | ">>=")
        {
            70 + 45 * d
        } else if sp && op(&["==", "!=", "<=>", "<=", ">="]) {
            85 + 45 * d
        } else if sp && op(&["+", "-"]) {
            95 + 45 * d
        } else if sp {
            160 + 55 * d
        } else {
            continue;
        };
        breaks.push(Break { at: k, level: sim.level(&toks[k..]), depth: nesting(&sim), penalty });
    }
    knuth_plass(toks, &breaks)
}

// ---------------------------------------------------------------------------
// Includes
// ---------------------------------------------------------------------------

/// Strictly total, deterministic comparator for `#include` directives:
/// 1. Quoted `"..."` project headers before angled `<...>` system headers
/// 2. Case-insensitive lexicographical order
/// 3. Exact byte-order tie-breaker (guarantees strict total order regardless of input order)
pub fn compare_includes(a: &str, b: &str) -> std::cmp::Ordering {
    let a_sys = a.contains('<');
    let b_sys = b.contains('<');
    a_sys
        .cmp(&b_sys)
        .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

pub fn is_sortable_include(line: &str) -> bool {
    include_target(line).is_some()
}

/// The header of an `#include` line, with its quotes or brackets. None for `#include MACRO`.
fn include_target(line: &str) -> Option<&str> {
    let rest = trim_blanks(trim_blanks(line).strip_prefix('#')?).strip_prefix("include")?;
    let rest = trim_blanks(rest);
    let close = match rest.as_bytes().first()? {
        b'"' => '"',
        b'<' => '>',
        _ => return None,
    };
    rest[1..].find(close).map(|at| &rest[..at + 2])
}

// ---------------------------------------------------------------------------
// Universal 3-Layer Commutativity-Preserving Include Topological Sort
// (Zero Hardcoded Header Lists + Static Macro Def/Use DAG + Clang Oracle)
// ---------------------------------------------------------------------------

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Default)]
struct HeaderMacros {
    defs: HashSet<String>,
    conds: HashSet<String>,
}

/// Discovers the system C++ include search paths once from `clang++ -E -x c++ - -v`.
fn system_include_dirs() -> &'static [String] {
    static DIRS: OnceLock<Vec<String>> = OnceLock::new();
    DIRS.get_or_init(|| {
        let tc = crate::clang_sema::ClangToolchain::discover();
        let Some(clang_pp) = tc.clang_pp.as_ref() else {
            return Vec::new();
        };
        let mut cmd = Command::new(clang_pp);
        cmd.args(["-E", "-x", "c++", "-std=c++23", "-", "-v"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let Ok(out) = cmd.output() else { return Vec::new(); };
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut dirs = Vec::new();
        let mut in_list = false;
        for line in stderr.lines() {
            let t = line.trim();
            if t.starts_with("#include <...> search starts here:") {
                in_list = true;
                continue;
            }
            if t.starts_with("End of search list.") {
                break;
            }
            if in_list && !t.is_empty() {
                let p = slashes(t.split(" (framework").next().unwrap_or(t).trim());
                if is_dir(&p) && !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
        dirs
    })
}

fn learned_edge_cache() -> &'static Mutex<HashSet<(String, String)>> {
    static EDGES: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    EDGES.get_or_init(|| Mutex::new(HashSet::new()))
}

fn loaded_edge_roots() -> &'static Mutex<HashSet<String>> {
    static ROOTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ROOTS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn find_workspace_root_for(file_path: &str) -> Option<String> {
    let abs = absolute(file_path);
    let mut cur = std::path::Path::new(&abs).parent();
    while let Some(d) = cur {
        if d.join("kaon.build").is_file()
            || d.join("meson.build").is_file()
            || d.join("CMakeLists.txt").is_file()
            || d.join(".kaon").is_dir()
            || d.join(".git").exists()
        {
            return Some(slashes(&d.to_string_lossy()));
        }
        cur = d.parent();
    }
    std::path::Path::new(&abs).parent().map(|d| slashes(&d.to_string_lossy()))
}

fn load_workspace_edges(root: &str) {
    let should_load = loaded_edge_roots()
        .lock()
        .ok()
        .map(|mut r| r.insert(root.to_string()))
        .unwrap_or(false);
    if !should_load {
        return;
    }
    let path = join(&join(root, ".kaon"), "include-edges.txt");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    if let Ok(mut g) = learned_edge_cache().lock() {
        for line in text.lines() {
            if let Some((a, b)) = line.split_once('\t') {
                if !a.is_empty() && !b.is_empty() {
                    g.insert((a.to_string(), b.to_string()));
                }
            }
        }
    }
}

fn persist_workspace_edges(root: &str, pairs: &[(String, String)]) {
    if pairs.is_empty() {
        return;
    }
    let kaon_dir = join(root, ".kaon");
    let _ = crate::util::mkdir(&kaon_dir);
    let path = join(&kaon_dir, "include-edges.txt");
    let mut existing: HashSet<(String, String)> = HashSet::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            if let Some((a, b)) = line.split_once('\t') {
                existing.insert((a.to_string(), b.to_string()));
            }
        }
    }
    let mut added = false;
    for p in pairs {
        if existing.insert(p.clone()) {
            added = true;
        }
    }
    if added {
        let mut sorted: Vec<(String, String)> = existing.into_iter().collect();
        sorted.sort();
        let body: String = sorted.into_iter().map(|(a, b)| format!("{a}\t{b}\n")).collect();
        let _ = std::fs::write(&path, body);
    }
}

fn header_macro_cache() -> &'static Mutex<HashMap<String, HeaderMacros>> {
    static CACHE: OnceLock<Mutex<HashMap<String, HeaderMacros>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical_target_key(target: &str) -> String {
    target[1..target.len().saturating_sub(1)]
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn resolve_header_on_disk(target: &str, extra_dirs: &[String]) -> Option<String> {
    let inner = target.get(1..target.len().saturating_sub(1))?.replace('\\', "/");
    for d in extra_dirs {
        let cand = slashes(&join(d, &inner));
        if std::path::Path::new(&cand).is_file() {
            return Some(cand);
        }
    }
    for d in system_include_dirs() {
        let cand = slashes(&join(d, &inner));
        if std::path::Path::new(&cand).is_file() {
            return Some(cand);
        }
    }
    None
}

/// Extracts preprocessor `#define`/`#undef` definitions and `#ifdef`/`#ifndef`/`#if`/`#elif`
/// condition identifiers from a header (excluding its own top-level include guard).
fn scan_header_macros(path: &str) -> HeaderMacros {
    if let Ok(cache) = header_macro_cache().lock() {
        if let Some(m) = cache.get(path) {
            return m.clone();
        }
    }
    let mut out = HeaderMacros::default();
    let Ok(bytes) = std::fs::read(path) else { return out; };
    let slice = &bytes[..bytes.len().min(256 * 1024)];
    let text = String::from_utf8_lossy(slice);
    let mut own_guard: Option<String> = None;
    let mut first_directive = true;

    for raw in text.lines() {
        let t = raw.trim();
        let Some(rest) = t.strip_prefix('#') else { continue };
        let rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("ifndef").filter(|r| r.starts_with([' ', '\t'])) {
            if let Some(id) = after.split_whitespace().next() {
                if first_directive {
                    own_guard = Some(id.to_string());
                } else {
                    out.conds.insert(id.to_string());
                }
            }
        } else if let Some(after) = rest.strip_prefix("ifdef").filter(|r| r.starts_with([' ', '\t'])) {
            if let Some(id) = after.split_whitespace().next() {
                out.conds.insert(id.to_string());
            }
        } else if let Some(after) = rest.strip_prefix("define").filter(|r| r.starts_with([' ', '\t'])) {
            let id: String = after
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !id.is_empty() && own_guard.as_deref() != Some(id.as_str()) {
                out.defs.insert(id);
            }
        } else if let Some(after) = rest.strip_prefix("undef").filter(|r| r.starts_with([' ', '\t'])) {
            if let Some(id) = after.split_whitespace().next() {
                out.defs.insert(id.to_string());
            }
        } else if let Some(after) = rest
            .strip_prefix("if")
            .or_else(|| rest.strip_prefix("elif"))
            .filter(|r| r.starts_with([' ', '\t', '(']))
        {
            // Extract identifiers tested in `#if` / `#elif` expressions.
            let b = after.as_bytes();
            let mut k = 0;
            while k < b.len() {
                if b[k].is_ascii_alphabetic() || b[k] == b'_' {
                    let st = k;
                    while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
                        k += 1;
                    }
                    let word = &after[st..k];
                    if word != "defined" && own_guard.as_deref() != Some(word) {
                        out.conds.insert(word.to_string());
                    }
                } else {
                    k += 1;
                }
            }
        }
        first_directive = false;
    }
    if let Ok(mut cache) = header_macro_cache().lock() {
        cache.insert(path.to_string(), out.clone());
    }
    out
}

fn macros_interfere(a: &HeaderMacros, b: &HeaderMacros) -> bool {
    a.defs.iter().any(|m| b.conds.contains(m) || b.defs.contains(m))
        || b.defs.iter().any(|m| a.conds.contains(m))
}

/// Files that aren't standard headers (such as `.inc` and `.def` X-macros) are intentionally
/// included in a specific position or multiple times, so their block is left untouched.
fn may_sort(block: &[String]) -> bool {
    block.iter().filter_map(|l| include_target(l)).all(|t| {
        let name = t[1..t.len() - 1].rsplit(['/', '\\']).next().unwrap_or(t);
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        ext.is_none_or(|e| matches!(e.as_str(), "h" | "hh" | "hpp" | "hxx" | "h++"))
    })
}

#[derive(Clone, Eq, PartialEq)]
struct HeapKey<'a> {
    line: &'a str,
    idx: usize,
}

impl Ord for HeapKey<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        compare_includes(self.line, other.line).then_with(|| self.idx.cmp(&other.idx))
    }
}

impl PartialOrd for HeapKey<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Canonical min-heap Kahn topological sort over an acyclic precedence DAG (`u < v`).
/// Guarantees strict determinism, strict idempotency, and exact alphabetical order for commuting headers.
fn topo_sort_includes(items: &[String], edges: &[(usize, usize)]) -> Vec<String> {
    let n = items.len();
    let mut adj = vec![Vec::new(); n];
    let mut indeg = vec![0usize; n];
    let mut seen_edge = HashSet::new();
    for &(u, v) in edges {
        if u < v && v < n && seen_edge.insert((u, v)) {
            adj[u].push(v);
            indeg[v] += 1;
        }
    }
    let mut heap: BinaryHeap<Reverse<HeapKey<'_>>> = BinaryHeap::new();
    for i in 0..n {
        if indeg[i] == 0 {
            heap.push(Reverse(HeapKey { line: &items[i], idx: i }));
        }
    }
    let mut out = Vec::with_capacity(n);
    while let Some(Reverse(HeapKey { idx, .. })) = heap.pop() {
        out.push(items[idx].clone());
        for &nxt in &adj[idx] {
            indeg[nxt] -= 1;
            if indeg[nxt] == 0 {
                heap.push(Reverse(HeapKey { line: &items[nxt], idx: nxt }));
            }
        }
    }
    out
}

fn is_matching_main_header(file_path: &str, include_line: &str) -> bool {
    let fbase = slashes(file_path);
    let fname = fbase.rsplit('/').next().unwrap_or(&fbase);
    let Some((fstem, fext)) = fname.rsplit_once('.') else { return false };
    if !matches!(fext.to_ascii_lowercase().as_str(), "c" | "cc" | "cpp" | "cxx" | "c++" | "m" | "mm") {
        return false;
    }
    let Some(t) = include_target(include_line) else { return false };
    if !t.starts_with('"') {
        return false;
    }
    let hname = t[1..t.len() - 1].rsplit(['/', '\\']).next().unwrap_or("");
    let Some((hstem, _)) = hname.rsplit_once('.') else { return false };
    fstem.eq_ignore_ascii_case(hstem)
}

fn run_clang_preamble_check(preamble: &str, extra_dirs: &[String]) -> Option<Vec<String>> {
    let tc = crate::clang_sema::ClangToolchain::discover();
    let clang_pp = tc.clang_pp.as_ref()?;
    let mut cmd = Command::new(clang_pp);
    cmd.args(["-x", "c++", "-std=c++23", "-fsyntax-only"]);
    for d in extra_dirs {
        cmd.arg(format!("-I{d}"));
    }
    cmd.arg("-");
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(preamble.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let errs: Vec<String> = stderr
        .lines()
        .filter(|l| l.contains(": error:") || l.contains(": fatal error:"))
        .map(String::from)
        .collect();
    Some(errs)
}

/// Universal commutativity-preserving `#include` block sort:
/// 1. Deduplicates while preserving first occurrence.
/// 2. Pins TU's own matching main header (`foo.h` in `foo.cpp`) first.
/// 3. Builds static preprocessor macro def/use commutativity edges + learned workspace edges.
/// 4. Runs canonical min-heap Kahn topological sort.
/// 5. When `file_path` is provided and order changed, speculatively verifies the preamble with
///    Clang (0 new errors) and learns minimal precedence edges on any non-standalone type conflict.
pub fn sort_include_block_with_context(block: &mut Vec<String>, file_path: Option<&str>) {
    if !may_sort(block) || block.len() <= 1 {
        return;
    }
    // Deduplicate preserving first occurrence.
    let mut unique = Vec::with_capacity(block.len());
    let mut seen = HashSet::new();
    for l in block.iter() {
        if seen.insert(l.clone()) {
            unique.push(l.clone());
        }
    }
    if unique.len() <= 1 {
        *block = unique;
        return;
    }

    let mut extra_dirs = Vec::new();
    let ws_root = file_path.and_then(find_workspace_root_for);
    if let Some(ref root) = ws_root {
        load_workspace_edges(root);
    }
    if let Some(fp) = file_path {
        let fp_s = slashes(fp);
        let d = crate::util::dirname(&fp_s);
        if !d.is_empty() {
            extra_dirs.push(d.to_string());
        }
    }

    let targets: Vec<Option<String>> = unique
        .iter()
        .map(|l| include_target(l).map(canonical_target_key))
        .collect();
    let macros: Vec<Option<HeaderMacros>> = unique
        .iter()
        .map(|l| {
            let t = include_target(l)?;
            let p = resolve_header_on_disk(t, &extra_dirs)?;
            Some(scan_header_macros(&p))
        })
        .collect();

    let mut edges: Vec<(usize, usize)> = Vec::new();
    // Pin TU's own main header first (e.g. `widget.h` in `widget.cpp`).
    if let Some(fp) = file_path {
        if is_matching_main_header(fp, &unique[0]) {
            for j in 1..unique.len() {
                edges.push((0, j));
            }
        }
    }
    // Layer 1: Static preprocessor macro commutativity edges + previously learned edges.
    let learned = learned_edge_cache().lock().ok().map(|g| g.clone()).unwrap_or_default();
    for i in 0..unique.len() {
        for j in (i + 1)..unique.len() {
            let macro_dep = matches!((&macros[i], &macros[j]), (Some(a), Some(b)) if macros_interfere(a, b));
            let learned_dep = matches!((&targets[i], &targets[j]), (Some(a), Some(b)) if learned.contains(&(a.clone(), b.clone())));
            if macro_dep || learned_dep {
                edges.push((i, j));
            }
        }
    }

    let candidate = topo_sort_includes(&unique, &edges);
    if candidate == unique {
        *block = candidate;
        return;
    }

    // Layer 3: When formatting a concrete file and all headers resolved on disk, speculatively verify
    // with Clang to catch non-standalone type dependencies (zero hardcoded header lists!).
    let all_resolved = macros.iter().all(|m| m.is_some());
    if file_path.is_some() && all_resolved {
        let orig_preamble = format!("{}\n", unique.join("\n"));
        let cand_preamble = format!("{}\n", candidate.join("\n"));
        if let (Some(orig_errs), Some(cand_errs)) = (
            run_clang_preamble_check(&orig_preamble, &extra_dirs),
            run_clang_preamble_check(&cand_preamble, &extra_dirs),
        ) {
            if cand_errs.len() > orig_errs.len() {
                // Find headers that moved earlier than an original predecessor and lock minimal edges.
                let mut refined_edges = edges.clone();
                let mut newly_learned = Vec::new();
                for j in 0..unique.len() {
                    let pos_j = candidate.iter().position(|x| x == &unique[j]).unwrap_or(j);
                    for i in 0..j {
                        let pos_i = candidate.iter().position(|x| x == &unique[i]).unwrap_or(i);
                        if pos_j < pos_i {
                            // Candidate swapped (i, j); test if locking i -> j fixes the preamble.
                            let mut trial_edges = refined_edges.clone();
                            trial_edges.push((i, j));
                            let trial = topo_sort_includes(&unique, &trial_edges);
                            let trial_pre = format!("{}\n", trial.join("\n"));
                            if let Some(te) = run_clang_preamble_check(&trial_pre, &extra_dirs) {
                                if te.len() <= orig_errs.len() {
                                    refined_edges.push((i, j));
                                    if let (Some(a), Some(b)) = (&targets[i], &targets[j]) {
                                        newly_learned.push((a.clone(), b.clone()));
                                    }
                                    if let Some(ref root) = ws_root {
                                        persist_workspace_edges(root, &newly_learned);
                                    }
                                    if let Ok(mut g) = learned_edge_cache().lock() {
                                        for pair in newly_learned {
                                            g.insert(pair);
                                        }
                                    }
                                    *block = trial;
                                    return;
                                }
                            }
                        }
                    }
                }
                // Multiple interacting non-standalone headers: preserve original order safely.
                *block = unique;
                return;
            }
        }
    }
    *block = candidate;
}

/// Sorts a block of `#include` lines using the universal commutativity-preserving topological sort.
pub fn sort_include_block(block: &mut Vec<String>) {
    sort_include_block_with_context(block, None);
}

/// Sorts contiguous `#include` lines with commutativity-preserving topological sort and removes
/// repeated ones. Blank lines and anything else are borders.
fn sort_includes_for_file(file_path: Option<&str>, text: &str) -> String {
    let doc = CppLines::new(text);
    let include = |n: usize| {
        let l = &doc.lines[n];
        doc.directive[n]
            && !doc.off[n]
            && l.inside.is_none()
            && !doc.after_splice(n)
            && !doc.crosses(n)
            && is_sortable_include(&text[l.start..l.end])
    };
    let mut out = String::with_capacity(text.len());
    let mut n = 0;
    while n < doc.lines.len() {
        let mut block: Vec<String> = Vec::new();
        while n < doc.lines.len() && include(n) {
            block.push(normalize_directive(&text[doc.lines[n].start..doc.lines[n].end]));
            n += 1;
        }
        if block.is_empty() {
            out.push_str(&text[doc.lines[n].start..doc.lines[n].end]);
            out.push('\n');
            n += 1;
            continue;
        }
        sort_include_block_with_context(&mut block, file_path);
        for l in block {
            out.push_str(&l);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
fn sort_includes(text: &str) -> String {
    sort_includes_for_file(None, text)
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

fn collect_files(dir: &str, include_cpp: bool, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = slashes(&join(dir, &name));
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if !matches!(name.as_str(), ".git" | "build" | "builddir" | "target" | "node_modules" | ".cache") {
                collect_files(&path, include_cpp, out);
            }
        } else if is_build_file(&path) || (include_cpp && is_cpp_file(&path)) {
            out.push(path);
        }
    }
}

/// `kaon fmt [--check] [--build-only] [--no-sort-includes] [FILE_OR_DIR...]`
pub fn fmt_cmd(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    let mut sort = true;
    let mut include_cpp = true;
    let mut inputs = Vec::new();

    for a in args {
        if a == "--check" {
            check = true;
        } else if a == "--build-only" {
            include_cpp = false;
        } else if a == "--no-sort-includes" {
            sort = false;
        } else if a.starts_with('-') {
            return Err(format!("fmt: unknown option {a}"));
        } else {
            inputs.push(absolute(a));
        }
    }
    if inputs.is_empty() {
        inputs.push(absolute("."));
    }

    let mut files = Vec::new();
    for inp in inputs {
        if is_dir(&inp) {
            collect_files(&inp, include_cpp, &mut files);
        } else if is_file(&inp) {
            files.push(inp);
        } else {
            return Err(format!("fmt: `{inp}` does not exist"));
        }
    }
    files.sort();
    files.dedup();

    let (mut changed, mut failed) = (0usize, 0usize);
    for f in &files {
        // One that can't be formatted, such as with text that isn't UTF-8, doesn't stop the others.
        let result = std::fs::read_to_string(f).map_err(|e| format!("can't read {f}: {e}")).and_then(|orig| {
            let formatted = if is_cpp_file(f) {
                format_cpp_for_file_with(Some(f), &orig, sort && sorts_includes(f))
            } else {
                format_source(&orig).map_err(|e| format!("{f}: {e}"))?
            };
            Ok((orig, formatted))
        });
        let (orig, formatted) = match result {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{} {e}", paint("Skipped:", 31));
                failed += 1;
                continue;
            }
        };
        if formatted != orig {
            changed += 1;
            if check {
                println!("{} {f}", paint("Needs format:", 33));
            } else {
                write_if_changed(f, &formatted)?;
                println!("{} {f}", paint("Formatted:", 32));
            }
        }
    }
    if changed == 0 {
        println!("kaon fmt: {} file(s) already formatted", files.len() - failed);
    }
    Ok(u8::from(failed > 0 || check && changed > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorting_can_be_turned_off() {
        let src = "#include \"z.h\"\n#include \"a.h\"\n#include \"z.h\"\nint  a;\n";
        assert_eq!(format_cpp_with(src, false), src.replace("int  a", "int a"));
        assert!(format_cpp_with(src, true).starts_with("#include \"a.h\"\n#include \"z.h\"\nint"));
        for off in ["SortIncludes: Never\n", "A: b\nSortIncludes: false # x\n", "SortIncludes:\n  Enabled: false\n"] {
            assert!(turns_sorting_off(off), "{off}");
        }
        for on in ["", "SortIncludes: true\n", "SortIncludes:\n  Enabled: true\nOther:\n  Enabled: false\n", "#SortIncludes: Never\n"] {
            assert!(!turns_sorting_off(on), "{on}");
        }
    }

    /// Formats, and checks that doing it again changes nothing.
    fn cpp(src: &str) -> String {
        let got = format_cpp(src);
        assert_eq!(format_cpp(&got), got, "not idempotent");
        got
    }

    fn build(src: &str) -> String {
        let got = format_source(src).unwrap();
        assert_eq!(format_source(&got).unwrap(), got, "not idempotent");
        got
    }

    #[test]
    fn formats_blocks_and_keywords_cleanly() {
        let messy = "project('demo','cpp')\nif true\nexecutable('app',\n'main.cpp',\ninstall:true,\n)\nendif\n";
        let expected = "\
project('demo', 'cpp')
if true
  executable('app',
    'main.cpp',
    install: true,
  )
endif
";
        assert_eq!(build(messy), expected);
    }

    #[test]
    fn formats_cpp_canonical_style_and_sorts_includes_deterministically() {
        let messy = "\
#include <vector>
#include \"zeta.hpp\"
#include <algorithm>
#include \"alpha.hpp\"
#include <vector>

namespace demo {
class Widget{
public:
int compute(int a,int b){
if(a>b){
for(int i=0;i<a;++i){
b+=i;
}
}
return b;
}
private:
int x_ = 0;
};
}
";
        let expected = "\
#include \"alpha.hpp\"\n#include \"zeta.hpp\"\n#include <algorithm>\n#include <vector>\n\nnamespace demo {\nclass Widget {\npublic:\n  int compute(int a, int b) {\n    if (a>b) {\n      for (int i=0; i<a; ++i) {\n        b+=i;\n      }\n    }\n    return b;\n  }\nprivate:\n  int x_ = 0;\n};\n}\n";
        assert_eq!(cpp(messy), expected);
    }

    #[test]
    fn preserves_raw_strings_and_strict_include_tiebreak() {
        let src = "#include \"b.hpp\"\n#include \"B.hpp\"\nint f() {\nconst char* s = R\"raw(\n  keep   spaces\n)raw\";\nreturn 0;\n}\n";
        let rev = "#include \"B.hpp\"\n#include \"b.hpp\"\nint f() {\nconst char* s = R\"raw(\n  keep   spaces\n)raw\";\nreturn 0;\n}\n";
        let got = cpp(src);
        assert_eq!(got, cpp(rev), "include sort must be permutation-invariant");
        assert!(got.contains("  keep   spaces\n"));
    }

    #[test]
    fn knuth_plass_wraps_cpp23_and_build_files_optimally_and_idempotently() {
        // 1. Long boolean condition breaks cleanly before `&&` with balanced lines (<= 100 cols).
        let long_bool = "bool check(int alpha_count, int beta_count, int gamma_count, int delta_count) {\n  return alpha_count > 10 && beta_count > 20 && gamma_count > 30 && delta_count > 40 && alpha_count < 999;\n}\n";
        let got_bool = cpp(long_bool);
        assert!(got_bool.lines().all(|l| l.len() <= MAX_COL), "overflowed MAX_COL:\n{got_bool}");
        assert!(got_bool.contains("\n      && "), "expected break before && with 4-space continuation:\n{got_bool}");

        // 2. Long function call wraps at outer commas, never stranding an orphan.
        let long_call = "void run() {\n  dispatch_render_pipeline(primary_viewport_handle, secondary_shadow_atlas, ambient_occlusion_buffer, final_color_target);\n}\n";
        let got_call = cpp(long_call);
        assert!(got_call.lines().all(|l| l.len() <= MAX_COL), "overflowed MAX_COL:\n{got_call}");
        assert!(got_call.lines().count() >= 4, "expected multi-line wrap:\n{got_call}");

        // 3. Long kaon.build call wraps cleanly at commas under MAX_COL.
        let long_build = "executable('kaon_engine', 'src/core_renderer.cpp', 'src/shadow_pipeline.cpp', 'src/virtual_geometry.cpp', 'src/audio_mixer.cpp')\n";
        let got_build = build(long_build);
        assert!(got_build.lines().all(|l| l.len() <= MAX_COL), "build overflowed MAX_COL:\n{got_build}");
        assert!(got_build.lines().count() > 1);
    }

    #[test]
    fn keeps_text_that_is_not_ascii() {
        let src = "const char* s = \"año ñandú €\";\nint año = 1; // señal\nconst char32_t c = U'😀';\n";
        assert_eq!(cpp(src), src);
        assert_eq!(cpp("\u{feff}#include <b>\n#include <a>\n"), "\u{feff}#include <a>\n#include <b>\n");
        assert_eq!(build("message('año ñandú €',f'€@x@') # señal\n"), "message('año ñandú €', f'€@x@') # señal\n");
    }

    #[test]
    fn wrapping_keeps_numbers_and_ellipses_whole() {
        let terms = ["a * 0.75", "b * 1e-5", "c * 1'000.5", "d * 0x1.8p-3", "e * .25f"];
        let mut lens = Vec::new();
        // Different widths, so that every place gets to be the one where the line is full.
        for pad in 0..60 {
            let sum = terms.repeat(4).join(" + ");
            let src = format!("double {}y = f({sum});\ntemplate <typename... Ts> auto g{}(Ts&&... args) {{ return h(std::forward<Ts>(args)..., std::forward<Ts>(args)...); }}\n", "x".repeat(pad), "z".repeat(pad));
            let got = cpp(&src);
            lens.push(got.lines().count());
            for part in terms.iter().flat_map(|t| t.split(" * ").skip(1)).chain(["args)..."]) {
                assert_eq!(got.matches(part).count(), src.matches(part).count(), "{part} in\n{got}");
            }
        }
        assert!(lens.iter().all(|&l| l > 3), "{lens:?}");
    }

    #[test]
    fn lines_with_a_backslash_stay_as_they_are() {
        let src = "const char* s = \"a,b   \\\n   c,d    e\";\n#define  M(a,b)   \\\n    f( a,b );   \\\n\n// comment   \\\n   goes  on\nint x = 1,\\\n    y   = 2;\n";
        assert_eq!(cpp(src), src);
        // As for GCC and Clang, also with blanks after it.
        let src = "// comment \\  \nint   not_code;\n";
        assert_eq!(cpp(src), src);
    }

    #[test]
    fn only_sorts_real_includes() {
        for src in [
            "const char* src = R\"(\n#include <z.h>\n#include <a.h>\n)\";\n",
            "/*\n#include <z.h>\n#include <a.h>\n*/\n",
            "#define X \\\n#include <z.h>\n#include MACRO\n#include <a.h>\n",
            // Not headers: the order and the number may count.
            "#include \"x.def\"\n#include \"a.inc\"\n#include \"x.def\"\n",
            "// clang-format off\n#include <z.h>\n#include <a.h>\n// clang-format on\n",
        ] {
            assert_eq!(cpp(src), src);
        }
    }

    #[test]
    fn keeps_the_order_that_headers_need() {
        // Zero hardcoded lists: test real universal macro-coupled, type-coupled, and self-header invariants.
        let dir = slashes(&format!(
            "{}/kaon_fmt_topo_inc_{}",
            std::env::temp_dir().display(),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        // 1. Macro-coupled custom headers: `z_loader.h` defines `CUSTOM_LOADER_ON`, `a_gl.h` tests `#ifndef CUSTOM_LOADER_ON`.
        //    Independent `m_util.h` still sorts cleanly around them!
        std::fs::write(join(&dir, "z_loader.h"), "#pragma once\n#define CUSTOM_LOADER_ON 1\n").unwrap();
        std::fs::write(join(&dir, "a_gl.h"), "#pragma once\n#ifndef CUSTOM_LOADER_ON\n#error loader first\n#endif\n").unwrap();
        std::fs::write(join(&dir, "m_util.h"), "#pragma once\ninline int util_fn() { return 1; }\n").unwrap();
        let f1 = join(&dir, "macro_test.cpp");
        let s1 = "#include \"z_loader.h\"\n#include \"m_util.h\"\n#include \"a_gl.h\"\n";
        let g1 = format_cpp_for_file(&f1, s1);
        let pos_z = g1.find("z_loader.h").unwrap();
        let pos_a = g1.find("a_gl.h").unwrap();
        assert!(pos_z < pos_a, "macro-coupled z_loader.h must stay before a_gl.h:\n{g1}");
        assert_eq!(format_cpp_for_file(&f1, &g1), g1, "topo sort must be strictly idempotent");

        // 2. Pure type-coupled non-standalone headers (ZERO macros): `z_types.h` defines `struct MyHandle`,
        //    `a_ext.h` uses `MyHandle` without including `z_types.h`. Caught by speculative Clang oracle!
        if crate::clang_sema::ClangToolchain::discover().clang_pp.is_some() {
            std::fs::write(join(&dir, "z_types.h"), "#pragma once\nstruct MyHandle { int id; };\n").unwrap();
            std::fs::write(join(&dir, "a_ext.h"), "#pragma once\ninline int read_h(MyHandle h) { return h.id; }\n").unwrap();
            let f2 = join(&dir, "type_test.cpp");
            let s2 = "#include \"z_types.h\"\n#include \"a_ext.h\"\n";
            let g2 = format_cpp_for_file(&f2, s2);
            assert!(g2.find("z_types.h").unwrap() < g2.find("a_ext.h").unwrap(), "Clang oracle must preserve z_types.h before a_ext.h:\n{g2}");
            assert_eq!(format_cpp_for_file(&f2, &g2), g2, "learned edge must be strictly idempotent");
            let edges_file = join(&join(&dir, ".kaon"), "include-edges.txt");
            let persisted = std::fs::read_to_string(&edges_file).unwrap_or_default();
            assert!(persisted.contains("z_types.h\ta_ext.h"), "expected persisted edge in {edges_file}, got: {persisted:?}");
        }

        // 3. TU main header (`widget.h` in `widget.cpp`) is universally pinned first.
        std::fs::write(join(&dir, "widget.h"), "#pragma once\nstruct Widget {};\n").unwrap();
        std::fs::write(join(&dir, "alpha.h"), "#pragma once\nstruct Alpha {};\n").unwrap();
        let f3 = join(&dir, "widget.cpp");
        let s3 = "#include \"widget.h\"\n#include \"m_util.h\"\n#include \"alpha.h\"\n";
        let g3 = format_cpp_for_file(&f3, s3);
        assert_eq!(g3, "#include \"widget.h\"\n#include \"alpha.h\"\n#include \"m_util.h\"\n");
        assert_eq!(format_cpp_for_file(&f3, &g3), g3);

        // 4. Blank lines still separate independent blocks.
        assert_eq!(cpp("#include <z>\n#include <a>\n\n#include <c>\n#include <b>\n"), "#include <a>\n#include <z>\n\n#include <b>\n#include <c>\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflows_overwrapped_calls_and_aligns_enums_idempotently() {
        let overwrapped = "void f() {\n  foo(\n      a,\n      b,\n      c);\n}\n";
        assert_eq!(cpp(overwrapped), "void f() {\n  foo(a, b, c);\n}\n");

        let enums = "enum Flag {\n  OK = 0,\n  ERR_TIMEOUT = 1,\n  ERR_IO = 2,\n};\n";
        let expected_enums = "enum Flag {\n  OK          = 0,\n  ERR_TIMEOUT = 1,\n  ERR_IO      = 2,\n};\n";
        assert_eq!(cpp(enums), expected_enums);
    }

    #[test]
    fn literals_dont_confuse_the_indentation() {
        for (line, end) in [
            ("int n = 1'000; if (n) {", "}"),
            ("auto s = R\"(((()\"; if (n) {", "}"),
            ("auto s = u8R\"x({{)\" \")x\"; if (n) {", "}"),
            ("auto s = LR\"({\"{)\"; if (n) {", "}"),
            ("char c = '{'; /* {{ ( */ if (n) { // ((", "}"),
            ("auto s = \"\\\"{(\"; if (n) {", "}"),
        ] {
            let src = format!("int main() {{\n{line}\nn++;\n{end}\nreturn n;\n}}\n");
            let expected = format!("int main() {{\n  {line}\n    n++;\n  {end}\n  return n;\n}}\n");
            assert_eq!(cpp(&src), expected);
        }
    }

    #[test]
    fn leaves_marked_code_alone() {
        let src = "int m[] = {\n  // clang-format off\n     1,0,\n     0,1,\n  // clang-format on\n     2,3,\n};\n";
        assert_eq!(cpp(src), src.replace("     2,3,", "  2, 3,"));
    }

    #[test]
    fn keeps_the_layout_of_comments() {
        let src = "void f() {\n/*\n * list:\n *   - a\n */\n/* a\n     b\n*/\nint x; /* c\n   d */ int y;\n}\n";
        let expected = "void f() {\n  /*\n   * list:\n   *   - a\n   */\n  /* a\n       b\n  */\n  int x; /* c\n   d */ int y;\n}\n";
        assert_eq!(cpp(src), expected);
    }

    #[test]
    fn keeps_blanks_that_end_the_first_line_of_a_raw_string() {
        let src = "auto s = R\"(a  \n  b)\";\n";
        assert_eq!(cpp(src), src);
        let src = "x = '''a:b  \n  c,d'''\nmessage('''it's a:b,c''', x)\n";
        assert_eq!(build(src), src);
    }

    #[test]
    fn enumerators_are_no_continuation() {
        assert_eq!(cpp("enum E {\nA,\nB,\n};\nint a = 1,\nb = 2;\n"), "enum E {\n  A,\n  B,\n};\nint a = 1,\n    b = 2;\n");
    }

    #[test]
    fn branches_of_the_preprocessor_count_once() {
        let src = "void f() {\n#if A\n  if (a) {\n#else\n  if (b) {\n#endif\n    g();\n  }\n}\nint x;\n";
        assert_eq!(cpp(src), src);
    }

    #[test]
    fn build_files_only_break_in_brackets() {
        let long = "a".repeat(120);
        let src = format!("foreach k, v : {{'{long}': 1, 'b': 2}}\n  message(k)\nendforeach\n");
        let got = build(&src);
        assert!(got.starts_with("foreach k, v : {"), "{got}");
        // Brackets that are closed after a string of many lines.
        assert_eq!(build("f('''a\nb''', [\n1])\nx = 1\n"), "f('''a\nb''', [\n    1])\nx = 1\n");
    }

    #[test]
    fn signature_sees_what_counts() {
        let same = |a, b| cpp_signature(a) == cpp_signature(b);
        assert!(same("int  a ;\n", "int a;\n"));
        assert!(!same("a + +b;\n", "a ++b;\n"));
        assert!(!same("#define A (x)\n", "#define A(x)\n"));
        assert!(!same("#define A x\n", "#define A\nx\n"));
        assert!(!same("\"a  b\"\n", "\"a b\"\n"));
        assert!(!same("// a\nb;\n", "// a b;\n"));
    }

    /// Formats every C++ file below `KAON_FMT_CORPUS` in memory. Prints those that were given up on.
    #[test]
    #[ignore = "needs a folder with code in KAON_FMT_CORPUS"]
    fn corpus() {
        let mut files = Vec::new();
        for dir in std::env::var("KAON_FMT_CORPUS").unwrap().split(';') {
            collect_files(dir, true, &mut files);
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let [done, gave_up, bad] = [0, 0, 0].map(std::sync::atomic::AtomicUsize::new);
        let add = |n: &std::sync::atomic::AtomicUsize| n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    while let Some(f) = files.get(add(&next)) {
                        let Ok(src) = std::fs::read_to_string(f) else { continue };
                        if !is_cpp_file(f) {
                            continue;
                        }
                        add(&done);
                        let got = format_cpp(&src);
                        if got == src {
                            let body = sort_includes(&with_lf(src.trim_start_matches('\u{feff}')));
                            if cpp_pass(&body) != body {
                                add(&gave_up);
                                println!("gave up: {f}");
                            }
                        } else if format_cpp(&got) != got {
                            add(&bad);
                            println!("not idempotent: {f}");
                        }
                    }
                });
            }
        });
        println!("{done:?} files, {gave_up:?} given up, {bad:?} not idempotent");
        assert_eq!(bad.into_inner(), 0);
    }
}
