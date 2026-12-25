//! Zero-dependency polyglot formatter for Kaon/Meson build files AND C/C++/ObjC/Headers.
//!
//! Supported files:
//! - Build files: `kaon.build`, `meson.build`, `kaon.options`, `meson.options`, `meson_options.txt`
//! - C/C++/ObjC: `.c`, `.cc`, `.cpp`, `.cxx`, `.h`, `.hpp`, `.hh`, `.hxx`, `.ixx`, `.cppm`, `.m`, `.mm`
//!
//! Built-in C/C++ styles (`--style=google|llvm|webkit|allman`) and `--sort-includes`.

use crate::paint;
use crate::parse;
use crate::util::{absolute, is_dir, is_file, join, slashes, write_if_changed};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CppStyle {
    Google,
    Llvm,
    WebKit,
    Allman,
}

impl CppStyle {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "google" => Ok(Self::Google),
            "llvm" => Ok(Self::Llvm),
            "webkit" => Ok(Self::WebKit),
            "allman" => Ok(Self::Allman),
            other => Err(format!("fmt: unknown style `{other}` (expected google, llvm, webkit, or allman)")),
        }
    }

    pub fn indent_str(self) -> &'static str {
        match self {
            Self::Google | Self::Llvm => "  ",
            Self::WebKit | Self::Allman => "    ",
        }
    }

    pub fn indent_namespaces(self) -> bool {
        matches!(self, Self::WebKit | Self::Allman)
    }

    pub fn break_before_braces(self) -> bool {
        matches!(self, Self::Allman)
    }
}

pub fn is_build_file(path: &str) -> bool {
    let name = slashes(path);
    let base = name.rsplit('/').next().unwrap_or(&name);
    matches!(
        base,
        "kaon.build" | "meson.build" | "kaon.options" | "meson.options" | "meson_options.txt"
    )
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

// ---------------------------------------------------------------------------
// Kaon / Meson Build File Formatter
// ---------------------------------------------------------------------------

/// Formats a Kaon/Meson build or options source string cleanly (2-space indentation, normalized
/// keyword spacing, preserved comments, single trailing newline). Validates syntax first.
pub fn format_source(src: &str) -> Result<String, String> {
    parse::parse(src).map_err(|e| format!("line {}: {}", e.line, e.msg))?;

    let mut out = String::with_capacity(src.len() + 32);
    let mut block_indent: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut prev_blank = false;
    let mut in_multiline_str = false;

    for raw_line in src.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if in_multiline_str {
            out.push_str(line);
            out.push('\n');
            if count_triple_quotes(line) % 2 == 1 {
                in_multiline_str = false;
            }
            prev_blank = false;
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_blank && !out.is_empty() {
                out.push('\n');
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        let is_dedent_kw = is_leading_keyword(trimmed, "endif")
            || is_leading_keyword(trimmed, "endforeach")
            || is_leading_keyword(trimmed, "else")
            || is_leading_keyword(trimmed, "elif");
        if is_dedent_kw {
            block_indent = block_indent.saturating_sub(1);
        }

        let leading_close = count_leading_closes(trimmed);
        let eff_bracket = bracket_depth.saturating_sub(leading_close);
        let indent_level = block_indent + eff_bracket;

        for _ in 0..indent_level {
            out.push_str("  ");
        }
        let normalized = normalize_line_spacing(trimmed);
        out.push_str(&normalized);
        out.push('\n');

        if count_triple_quotes(trimmed) % 2 == 1 {
            in_multiline_str = true;
            continue;
        }

        if is_leading_keyword(trimmed, "if")
            || is_leading_keyword(trimmed, "elif")
            || is_leading_keyword(trimmed, "else")
            || is_leading_keyword(trimmed, "foreach")
        {
            block_indent += 1;
        }

        let delta = bracket_delta(trimmed);
        bracket_depth = (bracket_depth as isize + delta).max(0) as usize;
    }

    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn is_leading_keyword(trimmed: &str, kw: &str) -> bool {
    if let Some(rest) = trimmed.strip_prefix(kw) {
        rest.is_empty() || rest.starts_with(|c: char| !c.is_ascii_alphanumeric() && c != '_')
    } else {
        false
    }
}

fn count_leading_closes(s: &str) -> usize {
    s.bytes().take_while(|b| matches!(b, b')' | b']' | b'}')).count()
}

fn count_triple_quotes(s: &str) -> usize {
    let b = s.as_bytes();
    let mut count = 0;
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i] == b'#' {
            break;
        }
        if b[i] == b'\'' && b[i + 1] == b'\'' && b[i + 2] == b'\'' {
            count += 1;
            i += 3;
            continue;
        }
        i += 1;
    }
    count
}

fn bracket_delta(s: &str) -> isize {
    let b = s.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut delta: isize = 0;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'#' => break,
            b'\'' => in_str = true,
            b'(' | b'[' | b'{' => delta += 1,
            b')' | b']' | b'}' => delta -= 1,
            _ => {}
        }
        i += 1;
    }
    delta
}

fn normalize_line_spacing(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let b = s.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c as char);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1] as char);
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == b'#' {
            out.push_str(&s[i..]);
            break;
        }
        if c == b'\'' {
            in_str = true;
            out.push('\'');
            i += 1;
            continue;
        }
        if c == b':' && i + 1 < b.len() && b[i + 1] != b' ' && b[i + 1] != b'\t' && b[i + 1] != b'\n' {
            if out.ends_with(' ') {
                out.pop();
            }
            out.push_str(": ");
            i += 1;
            continue;
        }
        if c == b',' && i + 1 < b.len() && !matches!(b[i + 1], b' ' | b'\t' | b'\n' | b')' | b']' | b'}') {
            out.push_str(", ");
            i += 1;
            continue;
        }
        out.push(c as char);
        i += 1;
    }
    out.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// C / C++ / ObjC / Header Formatter (Zero-Dependency, Idempotent)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BraceKind {
    Normal,
    Namespace,
    Switch,
    Class,
}

/// Formats C/C++/ObjC source or header text cleanly and idempotently.
/// Preserves raw strings (`R"d(...)d"`), normal strings, char literals, `//` and `/* ... */`
/// comments, and preprocessor macro continuations verbatim.
pub fn format_cpp(src: &str, style: CppStyle, sort_includes: bool) -> String {
    let raw_lines: Vec<&str> = src
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let lines: Vec<String> = if sort_includes {
        sort_include_blocks(&raw_lines)
    } else {
        raw_lines.iter().map(|s| (*s).to_string()).collect()
    };

    let indent_unit = style.indent_str();
    let mut out = String::with_capacity(src.len() + 64);
    let mut brace_stack: Vec<BraceKind> = Vec::new();
    let mut paren_depth: usize = 0;
    let mut in_block_comment = false;
    let mut raw_str_delim: Option<String> = None;
    let mut in_preproc_cont = false;
    let mut prev_blank = false;
    let mut pending_kind: Option<BraceKind> = None;

    for line in &lines {
        // Inside a multi-line raw string literal: emit completely verbatim.
        if let Some(ref delim) = raw_str_delim {
            out.push_str(line);
            out.push('\n');
            let end_pat = format!("){delim}\"");
            if line.contains(&end_pat) {
                raw_str_delim = None;
            }
            prev_blank = false;
            continue;
        }

        // Inside a multi-line preprocessor macro continuation (`\` on previous line).
        if in_preproc_cont {
            out.push_str(line.trim_end());
            out.push('\n');
            in_preproc_cont = line.trim_end().ends_with('\\');
            prev_blank = false;
            continue;
        }

        let trimmed = line.trim();

        // Inside a multi-line `/* ... */` comment.
        if in_block_comment {
            let level = effective_indent(&brace_stack, style);
            if trimmed.is_empty() {
                out.push('\n');
            } else {
                for _ in 0..level {
                    out.push_str(indent_unit);
                }
                if trimmed.starts_with('*') {
                    out.push(' ');
                }
                out.push_str(trimmed);
                out.push('\n');
            }
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            prev_blank = false;
            continue;
        }

        if trimmed.is_empty() {
            if !prev_blank && !out.is_empty() {
                out.push('\n');
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        // Preprocessor directives stay at column 0.
        if trimmed.starts_with('#') {
            let normalized = normalize_preproc(trimmed);
            out.push_str(&normalized);
            out.push('\n');
            in_preproc_cont = normalized.ends_with('\\');
            continue;
        }

        // Count leading closing braces `}` on this line to pop stack before computing indent.
        let lead_close_braces = trimmed.bytes().take_while(|&b| b == b'}').count();
        for _ in 0..lead_close_braces {
            brace_stack.pop();
        }
        let lead_close_parens = trimmed.bytes().take_while(|&b| b == b')' || b == b']').count();

        // Compute base indent level.
        let mut level = effective_indent(&brace_stack, style)
            + paren_depth.saturating_sub(lead_close_parens);

        // Outdent access specifiers (`public:`, `protected:`, `private:`) and `case:`/`default:` labels.
        let is_access = matches!(trimmed, "public:" | "protected:" | "private:")
            || trimmed.starts_with("public:")
            || trimmed.starts_with("protected:")
            || trimmed.starts_with("private:");
        let is_switch_label = is_leading_keyword(trimmed, "case")
            || (is_leading_keyword(trimmed, "default") && trimmed.contains(':'));

        if is_access && matches!(brace_stack.last(), Some(BraceKind::Class)) {
            level = level.saturating_sub(1);
        } else if is_switch_label && matches!(brace_stack.last(), Some(BraceKind::Switch)) {
            level = level.saturating_sub(1);
        }

        // Detect scope kind hints for `{` on this or the next line.
        if let Some(k) = detect_scope_kind(trimmed) {
            pending_kind = Some(k);
        }

        // Normalize C++ spacing outside strings/comments.
        let formatted_line = normalize_cpp_line(trimmed, &mut in_block_comment, &mut raw_str_delim);

        // Allman brace-breaking: if line ends with ` {` (not empty `{}` and not a comment/init list).
        if style.break_before_braces()
            && formatted_line.ends_with(" {")
            && !formatted_line.starts_with('{')
            && !formatted_line.contains("//")
            && !formatted_line.contains("/*")
            && !formatted_line.contains("= {")
            && !formatted_line.contains("return {")
        {
            let head = formatted_line[..formatted_line.len() - 2].trim_end();
            for _ in 0..level {
                out.push_str(indent_unit);
            }
            out.push_str(head);
            out.push('\n');
            for _ in 0..level {
                out.push_str(indent_unit);
            }
            out.push_str("{\n");
        } else {
            for _ in 0..level {
                out.push_str(indent_unit);
            }
            out.push_str(&formatted_line);
            out.push('\n');
        }

        // Update brace stack and paren depth from the rest of the line (after leading `}`).
        let rest = &trimmed[lead_close_braces..];
        let (b_open, b_close, p_delta) = scan_cpp_delimiters(rest);
        for _ in 0..b_open {
            let kind = pending_kind.take().unwrap_or(BraceKind::Normal);
            brace_stack.push(kind);
        }
        for _ in 0..b_close {
            brace_stack.pop();
        }
        if b_open == 0 && (trimmed.ends_with(';') || trimmed.ends_with('}')) {
            pending_kind = None;
        }
        paren_depth = (paren_depth as isize + p_delta).max(0) as usize;
    }

    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn effective_indent(stack: &[BraceKind], style: CppStyle) -> usize {
    stack
        .iter()
        .filter(|&&k| style.indent_namespaces() || k != BraceKind::Namespace)
        .count()
}

fn detect_scope_kind(trimmed: &str) -> Option<BraceKind> {
    if is_leading_keyword(trimmed, "namespace") && !trimmed.contains('=') {
        return Some(BraceKind::Namespace);
    }
    if is_leading_keyword(trimmed, "switch") {
        return Some(BraceKind::Switch);
    }
    if is_leading_keyword(trimmed, "class")
        || is_leading_keyword(trimmed, "struct")
        || is_leading_keyword(trimmed, "union")
        || (trimmed.starts_with("template") && (trimmed.contains(" class ") || trimmed.contains(" struct ")))
    {
        if !trimmed.ends_with(';') {
            return Some(BraceKind::Class);
        }
    }
    None
}

fn normalize_preproc(trimmed: &str) -> String {
    // Collapse `#   include` -> `#include`, keep macro bodies intact.
    if let Some(rest) = trimmed.strip_prefix('#') {
        let rest_t = rest.trim_start();
        format!("#{rest_t}")
    } else {
        trimmed.to_string()
    }
}

/// Sorts contiguous `#include` blocks: quoted `"..."` headers first (alphabetical),
/// then angled `<...>` headers (alphabetical), preserving blank lines and `#if` boundaries.
fn sort_include_blocks(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if is_sortable_include(lines[i]) {
            let start = i;
            while i < lines.len() && is_sortable_include(lines[i]) {
                i += 1;
            }
            let mut block: Vec<String> = lines[start..i].iter().map(|l| normalize_preproc(l.trim())).collect();
            block.sort_by(|a, b| {
                let a_sys = a.contains('<');
                let b_sys = b.contains('<');
                a_sys.cmp(&b_sys).then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
            });
            block.dedup();
            out.extend(block);
        } else {
            out.push(lines[i].to_string());
            i += 1;
        }
    }
    out
}

fn is_sortable_include(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('#') {
        return false;
    }
    let after = t[1..].trim_start();
    after.starts_with("include ") || after.starts_with("include\"") || after.starts_with("include<")
}

/// Normalizes spacing on a single C/C++ line while preserving strings, raw strings, and comments.
fn normalize_cpp_line(s: &str, in_block_comment: &mut bool, raw_str_delim: &mut Option<String>) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let b = s.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut in_char = false;

    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c as char);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1] as char);
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_char {
            out.push(c as char);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1] as char);
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        // Raw string literal R"delim(...)delim"
        if c == b'R' && i + 1 < b.len() && b[i + 1] == b'"' {
            if let Some(lparen) = s[i + 2..].find('(') {
                let delim = &s[i + 2..i + 2 + lparen];
                if delim.len() <= 16 && !delim.contains(char::is_whitespace) {
                    let end_pat = format!("){delim}\"");
                    let body_start = i + 2 + lparen + 1;
                    if let Some(end_off) = s[body_start..].find(&end_pat) {
                        let end = body_start + end_off + end_pat.len();
                        out.push_str(&s[i..end]);
                        i = end;
                        continue;
                    } else {
                        out.push_str(&s[i..]);
                        *raw_str_delim = Some(delim.to_string());
                        return out.trim_end().to_string();
                    }
                }
            }
        }
        // Line comment `//`
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            out.push_str(&s[i..]);
            return out.trim_end().to_string();
        }
        // Block comment `/* ... */`
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            if let Some(end_off) = s[i + 2..].find("*/") {
                let end = i + 2 + end_off + 2;
                out.push_str(&s[i..end]);
                i = end;
                continue;
            } else {
                out.push_str(&s[i..]);
                *in_block_comment = true;
                return out.trim_end().to_string();
            }
        }
        if c == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        if c == b'\'' {
            in_char = true;
            out.push('\'');
            i += 1;
            continue;
        }
        // Control keyword spacing: `if(` -> `if (`, `for(`, `while(`, `switch(`, `catch(`
        if c == b'(' {
            for kw in ["if", "for", "while", "switch", "catch"] {
                if out.ends_with(kw) {
                    let before_idx = out.len() - kw.len();
                    let boundary = before_idx == 0
                        || !out.as_bytes()[before_idx - 1].is_ascii_alphanumeric()
                            && out.as_bytes()[before_idx - 1] != b'_';
                    if boundary {
                        out.push(' ');
                        break;
                    }
                }
            }
            out.push('(');
            i += 1;
            continue;
        }
        // Ensure space before `{` after `)` or identifier/keyword (e.g. `if (x){` -> `if (x) {`, `struct Foo{` -> `struct Foo {`)
        if c == b'{' && !out.is_empty() {
            let prev = out.as_bytes()[out.len() - 1];
            if prev == b')' || prev == b']' {
                out.push(' ');
            }
            out.push('{');
            i += 1;
            continue;
        }
        // Ensure single space after `,` when followed by non-whitespace/non-closing
        if c == b',' && i + 1 < b.len() && !matches!(b[i + 1], b' ' | b'\t' | b'\n' | b')' | b']' | b'}' | b'>') {
            out.push_str(", ");
            i += 1;
            continue;
        }
        // Ensure single space after `;` inside `for (int i = 0;i < n;++i)`
        if c == b';' && i + 1 < b.len() && !matches!(b[i + 1], b' ' | b'\t' | b'\n' | b')' | b'}') {
            out.push_str("; ");
            i += 1;
            continue;
        }
        // Collapse runs of multiple spaces outside strings/comments into one space.
        if c == b' ' || c == b'\t' {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        out.push(c as char);
        i += 1;
    }
    out.trim_end().to_string()
}

fn scan_cpp_delimiters(s: &str) -> (usize, usize, isize) {
    let b = s.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut in_char = false;
    let mut b_open = 0usize;
    let mut b_close = 0usize;
    let mut p_delta = 0isize;

    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_char {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            break;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            if let Some(end) = s[i + 2..].find("*/") {
                i += 2 + end + 2;
                continue;
            }
            break;
        }
        match c {
            b'"' => in_str = true,
            b'\'' => in_char = true,
            b'{' => b_open += 1,
            b'}' => {
                if b_open > 0 {
                    b_open -= 1;
                } else {
                    b_close += 1;
                }
            }
            b'(' | b'[' => p_delta += 1,
            b')' | b']' => p_delta -= 1,
            _ => {}
        }
        i += 1;
    }
    (b_open, b_close, p_delta)
}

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

/// `kaon fmt [--check] [--style=google|llvm|webkit|allman] [--sort-includes] [--build-only] [FILE_OR_DIR...]`
pub fn fmt_cmd(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    let mut style = CppStyle::Google;
    let mut sort_includes = false;
    let mut include_cpp = true;
    let mut inputs = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--check" {
            check = true;
        } else if a == "--sort-includes" {
            sort_includes = true;
        } else if a == "--build-only" {
            include_cpp = false;
        } else if a == "--style" {
            i += 1;
            let v = args.get(i).ok_or("fmt: --style needs a value")?;
            style = CppStyle::parse(v)?;
        } else if let Some(v) = a.strip_prefix("--style=") {
            style = CppStyle::parse(v)?;
        } else if a.starts_with('-') {
            return Err(format!("fmt: unknown option {a}"));
        } else {
            inputs.push(absolute(a));
        }
        i += 1;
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

    let mut changed = 0usize;
    for f in &files {
        let orig = std::fs::read_to_string(f).map_err(|e| format!("can't read {f}: {e}"))?;
        let formatted = if is_cpp_file(f) {
            format_cpp(&orig, style, sort_includes)
        } else {
            format_source(&orig).map_err(|e| format!("{f}: {e}"))?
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
    if check && changed > 0 {
        return Ok(1);
    }
    if changed == 0 {
        println!("kaon fmt: {} file(s) already formatted", files.len());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_blocks_and_keywords_cleanly() {
        let messy = "project('demo','cpp')\nif true\nexecutable('app',\n'main.cpp',\ninstall:true,\n)\nendif\n";
        let got = format_source(messy).unwrap();
        let expected = "\
project('demo', 'cpp')
if true
  executable('app',
    'main.cpp',
    install: true,
  )
endif
";
        assert_eq!(got, expected);
        assert_eq!(format_source(&got).unwrap(), got);
    }

    #[test]
    fn formats_cpp_google_style_and_sorts_includes_idempotently() {
        let messy = "\
#include <vector>
#include \"zeta.hpp\"
#include <algorithm>
#include \"alpha.hpp\"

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
        let got = format_cpp(messy, CppStyle::Google, true);
        let expected = "\
#include \"alpha.hpp\"
#include \"zeta.hpp\"
#include <algorithm>
#include <vector>

namespace demo {
class Widget{
public:
  int compute(int a, int b) {
    if (a>b) {
      for (int i=0; i<a; ++i) {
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
        assert_eq!(got, expected);
        // Strictly idempotent
        assert_eq!(format_cpp(&got, CppStyle::Google, true), got);
    }

    #[test]
    fn formats_cpp_allman_and_preserves_raw_strings() {
        let src = "int f() {\nconst char* s = R\"raw(\n  keep   spaces\n)raw\";\nreturn 0;\n}\n";
        let got = format_cpp(src, CppStyle::Allman, false);
        assert!(got.contains("int f()\n{\n"));
        assert!(got.contains("  keep   spaces\n"));
        assert_eq!(format_cpp(&got, CppStyle::Allman, false), got);
    }
}
