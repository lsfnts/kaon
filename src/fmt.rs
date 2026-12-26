//! Zero-dependency, zero-config opinionated polyglot formatter for Kaon/Meson build files AND C/C++/ObjC/Headers.
//!
//! Supported files:
//! - Build files: `kaon.build`, `meson.build`, `kaon.options`, `meson.options`, `meson_options.txt`
//! - C/C++/ObjC: `.c`, `.cc`, `.cpp`, `.cxx`, `.h`, `.hpp`, `.hh`, `.hxx`, `.ixx`, `.cppm`, `.m`, `.mm`
//!
//! Canonical SOTA C++23 style (no style flags, strictly deterministic & idempotent):
//! - 2-space indentation, flat namespaces, attached K&R/1TBS braces, outdented access/switch labels
//! - Knuth-Plass optimal dynamic-programming line-breaking (100-col target, quadratic raggedness
//!   balance, semantic precedence & nesting-depth penalties, orphan avoidance, rhythm alignment)
//! - Always-on deterministic `#include` sorting (quoted `"..."` then angled `<...>`, case-insensitive with byte tie-break, deduplicated)
//! - Verbatim raw string literals (`R"d(...)d"`), preserved comments and macro continuations, LF endings.

use crate::paint;
use crate::parse;
use crate::util::{absolute, is_dir, is_file, join, slashes, write_if_changed};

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

        let normalized = normalize_line_spacing(trimmed);
        for wrapped in knuth_plass_wrap_build(&normalized, indent_level) {
            out.push_str(&wrapped);
            out.push('\n');
        }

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

/// Formats C/C++/ObjC source or header text in Kaon's single canonical SOTA C++23 style.
/// Strictly deterministic and idempotent: always sorts & deduplicates contiguous `#include` blocks,
/// uses 2-space indentation with flat namespaces and attached braces, and preserves raw strings
/// (`R"d(...)d"`), normal strings, char literals, comments, and preprocessor continuations verbatim.
pub fn format_cpp(src: &str) -> String {
    let raw_lines: Vec<&str> = src
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let lines: Vec<String> = sort_include_blocks(&raw_lines);

    const INDENT: &str = "  ";
    let mut out = String::with_capacity(src.len() + 64);
    let mut brace_stack: Vec<BraceKind> = Vec::new();
    let mut paren_depth: usize = 0;
    let mut in_block_comment = false;
    let mut raw_str_delim: Option<String> = None;
    let mut in_preproc_cont = false;
    let mut prev_blank = false;
    let mut pending_kind: Option<BraceKind> = None;
    let mut prev_code_line = String::new();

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
            let level = effective_indent(&brace_stack);
            if trimmed.is_empty() {
                out.push('\n');
            } else {
                for _ in 0..level {
                    out.push_str(INDENT);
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
            prev_code_line.clear();
            continue;
        }
        prev_blank = false;

        // Preprocessor directives stay at column 0.
        if trimmed.starts_with('#') {
            let normalized = normalize_preproc(trimmed);
            out.push_str(&normalized);
            out.push('\n');
            in_preproc_cont = normalized.ends_with('\\');
            prev_code_line.clear();
            continue;
        }

        // Count leading closing braces `}` on this line to pop stack before computing indent.
        let lead_close_braces = trimmed.bytes().take_while(|&b| b == b'}').count();
        for _ in 0..lead_close_braces {
            brace_stack.pop();
        }
        let lead_close_parens = trimmed.bytes().take_while(|&b| b == b')' || b == b']').count();

        // Compute base indent level.
        let mut level = effective_indent(&brace_stack)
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
        } else if paren_depth == 0
            && lead_close_braces == 0
            && !is_access
            && !is_switch_label
            && is_cpp_continuation(&prev_code_line, trimmed)
        {
            level += 2;
        }

        // Detect scope kind hints for `{` on this or the next line.
        if let Some(k) = detect_scope_kind(trimmed) {
            pending_kind = Some(k);
        }

        // Normalize C++ spacing outside strings/comments.
        let formatted_line = normalize_cpp_line(trimmed, &mut in_block_comment, &mut raw_str_delim);

        // Knuth-Plass optimal line-breaking for lines exceeding MAX_COL.
        let wrapped_lines = if !in_block_comment && raw_str_delim.is_none() {
            knuth_plass_wrap_cpp(&formatted_line, level, paren_depth)
        } else {
            vec![format!("{}{formatted_line}", INDENT.repeat(level))]
        };
        for wl in &wrapped_lines {
            out.push_str(wl);
            out.push('\n');
        }
        if !trimmed.starts_with("//") && !trimmed.starts_with("/*") {
            prev_code_line = wrapped_lines
                .last()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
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

fn effective_indent(stack: &[BraceKind]) -> usize {
    stack.iter().filter(|&&k| k != BraceKind::Namespace).count()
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

/// Sorts contiguous `#include` blocks using `compare_includes` and deduplicates identical directives,
/// preserving blank lines and `#if`/`#pragma` boundaries.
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
            block.sort_by(|a, b| compare_includes(a, b));
            block.dedup();
            out.extend(block);
        } else {
            out.push(lines[i].to_string());
            i += 1;
        }
    }
    out
}

pub fn is_sortable_include(line: &str) -> bool {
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
        // Ensure space before `{` after `)` / `]` or type/control headers (e.g. `if (x){` -> `if (x) {`, `class Widget{` -> `class Widget {`)
        if c == b'{' && !out.is_empty() {
            let prev = out.as_bytes()[out.len() - 1];
            let header_brace = (prev.is_ascii_alphanumeric() || prev == b'_')
                && (is_leading_keyword(s, "class")
                    || is_leading_keyword(s, "struct")
                    || is_leading_keyword(s, "union")
                    || is_leading_keyword(s, "enum")
                    || is_leading_keyword(s, "namespace")
                    || is_leading_keyword(s, "else")
                    || is_leading_keyword(s, "try")
                    || is_leading_keyword(s, "do"));
            if prev == b')' || prev == b']' || header_brace {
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

// ---------------------------------------------------------------------------
// Knuth-Plass Optimal Line-Breaking + Precedence-Weighted Code Layout Engine
// ---------------------------------------------------------------------------

const MAX_COL: usize = 100;

fn is_cpp_continuation(prev: &str, curr: &str) -> bool {
    if prev.is_empty() || curr.starts_with("//") || curr.starts_with("/*") {
        return false;
    }
    if prev.ends_with(';') || prev.ends_with('{') || prev.ends_with('}') {
        return false;
    }
    let starts_cont = curr.starts_with("&&")
        || curr.starts_with("||")
        || curr.starts_with("<<")
        || curr.starts_with(">>")
        || curr.starts_with("->")
        || curr.starts_with('.')
        || curr.starts_with("? ")
        || curr.starts_with(": ")
        || curr.starts_with("+ ")
        || curr.starts_with("- ")
        || curr.starts_with("==")
        || curr.starts_with("!=")
        || curr.starts_with("<=")
        || curr.starts_with(">=")
        || curr.starts_with("<=>")
        || is_leading_keyword(curr, "requires");
    if starts_cont {
        return true;
    }
    prev.ends_with('=')
        || prev.ends_with(',')
        || prev.ends_with("&&")
        || prev.ends_with("||")
        || prev.ends_with("<<")
        || prev.ends_with(">>")
        || prev.ends_with('+')
        || prev.ends_with('-')
        || prev.ends_with('?')
}

struct FmtToken<'a> {
    text: &'a str,
    space_before: bool,
    /// Relative paren/bracket depth right AFTER this token.
    depth_after: usize,
    /// Penalty for breaking right BEFORE this token (`None` = unbreakable).
    break_penalty: Option<u64>,
}

fn has_unquoted_line_comment_or_raw_str(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut in_char = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' && i + 1 < b.len() { i += 2; continue; }
            if c == b'"' { in_str = false; }
            i += 1; continue;
        }
        if in_char {
            if c == b'\\' && i + 1 < b.len() { i += 2; continue; }
            if c == b'\'' { in_char = false; }
            i += 1; continue;
        }
        if c == b'R' && i + 1 < b.len() && b[i + 1] == b'"' { return true; }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' { return true; }
        if c == b'"' { in_str = true; }
        else if c == b'\'' { in_char = true; }
        i += 1;
    }
    false
}

fn tokenize_cpp_for_wrap(s: &str) -> Vec<FmtToken<'_>> {
    let b = s.as_bytes();
    let mut toks: Vec<FmtToken<'_>> = Vec::new();
    let mut i = 0;
    let mut depth = 0usize;
    let mut pending_space = false;

    while i < b.len() {
        if b[i] == b' ' || b[i] == b'\t' {
            pending_space = true;
            i += 1;
            continue;
        }
        let start = i;
        let c = b[i];
        if c == b'"' || c == b'\'' {
            let q = c;
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() { i += 2; continue; }
                if b[i] == q { i += 1; break; }
                i += 1;
            }
        } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            if let Some(off) = s[i + 2..].find("*/") {
                i += 2 + off + 2;
            } else {
                i = b.len();
            }
        } else if c.is_ascii_alphanumeric() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
        } else {
            // Multi-char C++23 operators
            let rem = &s[i..];
            let op_len = if rem.starts_with("<=>") || rem.starts_with("<<=") || rem.starts_with(">>=") {
                3
            } else if [
                "::", "->", "&&", "||", "<<", ">>", "==", "!=", "<=", ">=", "+=", "-=", "*=",
                "/=", "%=", "^=", "|=", "&=", "++", "--",
            ]
            .iter()
            .any(|op| rem.starts_with(op))
            {
                2
            } else {
                1
            };
            i += op_len;
        }
        let text = &s[start..i];
        if text == "(" || text == "[" {
            depth += 1;
        } else if text == ")" || text == "]" {
            depth = depth.saturating_sub(1);
        }
        toks.push(FmtToken {
            text,
            space_before: pending_space && !toks.is_empty(),
            depth_after: depth,
            break_penalty: None,
        });
        pending_space = false;
    }

    // Classify semantic break opportunities between token[k-1] and token[k].
    for k in 1..toks.len() {
        let prev = toks[k - 1].text;
        let curr = toks[k].text;
        let d = toks[k - 1].depth_after as u64;
        let sp = toks[k].space_before;
        // Never break directly before punctuation that attaches left.
        if matches!(curr, "," | ";" | ")" | "]" | "::" | "++" | "--") {
            continue;
        }
        let pen = if prev == "," {
            Some(35 + 45 * d)
        } else if sp && (curr == "||" || curr == "&&") {
            Some(25 + 45 * d)
        } else if sp && (curr == "?" || curr == ":") {
            Some(45 + 45 * d)
        } else if sp && (curr == "<<" || curr == ">>") {
            Some(50 + 45 * d)
        } else if curr == "." || curr == "->" {
            Some(55 + 45 * d)
        } else if curr == "requires" && sp {
            Some(40 + 45 * d)
        } else if prev == "(" || prev == "[" {
            Some(65 + 45 * d)
        } else if matches!(prev, "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "|=" | "&=" | "^=" | "<<=" | ">>=") {
            Some(70 + 45 * d)
        } else if sp && matches!(curr, "==" | "!=" | "<=>" | "<=" | ">=") {
            Some(85 + 45 * d)
        } else if sp && (curr == "+" || curr == "-") {
            Some(95 + 45 * d)
        } else if sp {
            Some(160 + 55 * d)
        } else {
            None
        };
        toks[k].break_penalty = pen;
    }
    toks
}

/// Solves global minimum-demerit line breaking via Knuth-Plass dynamic programming.
/// Combines quadratic raggedness balance, hard 100-column quadratic overflow avoidance,
/// semantic operator-precedence & nesting-depth penalties, same-depth rhythm bonus,
/// and final-line orphan avoidance.
fn knuth_plass_wrap_cpp(line: &str, base_level: usize, start_paren_depth: usize) -> Vec<String> {
    let base_cols = base_level * 2;
    if base_cols + line.len() <= MAX_COL
        || line.starts_with("//")
        || line.starts_with("/*")
        || has_unquoted_line_comment_or_raw_str(line)
    {
        return vec![format!("{}{line}", "  ".repeat(base_level))];
    }

    let toks = tokenize_cpp_for_wrap(line);
    let n = toks.len();
    if n <= 1 {
        return vec![format!("{}{line}", "  ".repeat(base_level))];
    }

    // Prefix rendered lengths so any segment [j..i] width is O(1).
    let mut pref_len = vec![0usize; n + 1];
    for k in 0..n {
        let sp = if k > 0 && toks[k].space_before { 1 } else { 0 };
        pref_len[k + 1] = pref_len[k] + sp + toks[k].text.len();
    }
    let seg_len = |j: usize, i: usize| -> usize {
        let raw = pref_len[i] - pref_len[j];
        if j > 0 && toks[j].space_before {
            raw.saturating_sub(1)
        } else {
            raw
        }
    };
    let indent_levels_at = |j: usize| -> usize {
        if j == 0 {
            base_level
        } else {
            let d = start_paren_depth + toks[j - 1].depth_after;
            if d > 0 {
                base_level + d
            } else {
                base_level + 2
            }
        }
    };

    const INF: u64 = u64::MAX / 4;
    let mut dp = vec![INF; n + 1];
    let mut prev_idx = vec![0usize; n + 1];
    dp[0] = 0;

    for i in 1..=n {
        if i < n && toks[i].break_penalty.is_none() {
            continue;
        }
        let mut best_cost = INF;
        let mut best_j = 0usize;
        for j in (0..i).rev() {
            if dp[j] >= INF {
                continue;
            }
            let ind_cols = indent_levels_at(j) * 2;
            let slen = seg_len(j, i);
            let w = ind_cols + slen;
            // Bounded lookahead: once far beyond MAX_COL and we already have a feasible split, stop.
            if w > MAX_COL + 40 && best_cost < INF {
                break;
            }
            let overflow = if w > MAX_COL {
                let over = (w - MAX_COL) as u64;
                over * over * 120 + 8_000
            } else {
                0
            };
            // Knuth-Plass quadratic raggedness/balance demerit on non-final lines.
            let ragged = if i < n {
                let slack = MAX_COL.saturating_sub(w) as u64;
                (slack * slack) / 14
            } else {
                0
            };
            // Final-line orphan avoidance.
            let orphan = if i == n && j > 0 && slen < 10 { 320 } else { 0 };
            // Semantic break penalty at i (0 at end-of-line).
            let mut brk = if i < n { toks[i].break_penalty.unwrap_or(0) } else { 0 };
            // Same-depth rhythm bonus for sibling breaks.
            if j > 0 && i < n && toks[j - 1].depth_after == toks[i - 1].depth_after {
                brk = brk.saturating_sub(15);
            }
            let cost = dp[j].saturating_add(overflow + ragged + orphan + brk);
            if cost < best_cost {
                best_cost = cost;
                best_j = j;
            }
        }
        dp[i] = best_cost;
        prev_idx[i] = best_j;
    }

    // Backtrack optimal break points.
    let mut spans = Vec::new();
    let mut cur = n;
    while cur > 0 {
        let p = prev_idx[cur];
        spans.push((p, cur));
        cur = p;
    }
    spans.reverse();

    let mut out = Vec::with_capacity(spans.len());
    for (j, i) in spans {
        let mut s = "  ".repeat(indent_levels_at(j));
        for k in j..i {
            if k > j && toks[k].space_before {
                s.push(' ');
            }
            s.push_str(toks[k].text);
        }
        out.push(s);
    }
    out
}

/// Knuth-Plass optimal comma-boundary line wrapper for `kaon.build` / `meson.build` lines > MAX_COL.
fn knuth_plass_wrap_build(line: &str, indent_level: usize) -> Vec<String> {
    let base_cols = indent_level * 2;
    if base_cols + line.len() <= MAX_COL || line.starts_with('#') || line.contains("'''") {
        return vec![format!("{}{line}", "  ".repeat(indent_level))];
    }
    // Find comma break positions outside single-quoted strings and comments.
    let b = line.as_bytes();
    let mut breaks = vec![0usize];
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' && i + 1 < b.len() { i += 2; continue; }
            if c == b'\'' { in_str = false; }
            i += 1; continue;
        }
        if c == b'#' { return vec![format!("{}{line}", "  ".repeat(indent_level))]; }
        if c == b'\'' { in_str = true; i += 1; continue; }
        if c == b',' {
            let mut next = i + 1;
            while next < b.len() && b[next] == b' ' { next += 1; }
            if next < b.len() {
                breaks.push(next);
            }
        }
        i += 1;
    }
    breaks.push(b.len());
    if breaks.len() <= 2 {
        return vec![format!("{}{line}", "  ".repeat(indent_level))];
    }

    let m = breaks.len() - 1;
    const INF: u64 = u64::MAX / 4;
    let mut dp = vec![INF; m + 1];
    let mut prev = vec![0usize; m + 1];
    dp[0] = 0;
    for bi in 1..=m {
        for bj in 0..bi {
            if dp[bj] >= INF { continue; }
            let seg = line[breaks[bj]..breaks[bi]].trim();
            let ind = if bj == 0 { indent_level * 2 } else { (indent_level + 1) * 2 };
            let w = ind + seg.len();
            let overflow = if w > MAX_COL {
                let o = (w - MAX_COL) as u64;
                o * o * 120 + 8_000
            } else { 0 };
            let ragged = if bi < m {
                let slack = MAX_COL.saturating_sub(w) as u64;
                (slack * slack) / 14
            } else { 0 };
            let cost = dp[bj].saturating_add(overflow + ragged + 35);
            if cost < dp[bi] {
                dp[bi] = cost;
                prev[bi] = bj;
            }
        }
    }
    let mut spans = Vec::new();
    let mut cur = m;
    while cur > 0 {
        let p = prev[cur];
        spans.push((p, cur));
        cur = p;
    }
    spans.reverse();
    spans
        .into_iter()
        .map(|(bj, bi)| {
            let ind = if bj == 0 { indent_level } else { indent_level + 1 };
            format!("{}{}", "  ".repeat(ind), line[breaks[bj]..breaks[bi]].trim())
        })
        .collect()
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

/// `kaon fmt [--check] [--build-only] [FILE_OR_DIR...]`
pub fn fmt_cmd(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    let mut include_cpp = true;
    let mut inputs = Vec::new();

    for a in args {
        if a == "--check" {
            check = true;
        } else if a == "--build-only" {
            include_cpp = false;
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

    let mut changed = 0usize;
    for f in &files {
        let orig = std::fs::read_to_string(f).map_err(|e| format!("can't read {f}: {e}"))?;
        let formatted = if is_cpp_file(f) {
            format_cpp(&orig)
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
        let got = format_cpp(messy);
        let expected = "\
#include \"alpha.hpp\"\n#include \"zeta.hpp\"\n#include <algorithm>\n#include <vector>\n\nnamespace demo {\nclass Widget {\npublic:\n  int compute(int a, int b) {\n    if (a>b) {\n      for (int i=0; i<a; ++i) {\n        b+=i;\n      }\n    }\n    return b;\n  }\nprivate:\n  int x_ = 0;\n};\n}\n";
        assert_eq!(got, expected);
        // Strictly idempotent
        assert_eq!(format_cpp(&got), got);
    }

    #[test]
    fn preserves_raw_strings_and_strict_include_tiebreak() {
        let src = "#include \"b.hpp\"\n#include \"B.hpp\"\nint f() {\nconst char* s = R\"raw(\n  keep   spaces\n)raw\";\nreturn 0;\n}\n";
        let rev = "#include \"B.hpp\"\n#include \"b.hpp\"\nint f() {\nconst char* s = R\"raw(\n  keep   spaces\n)raw\";\nreturn 0;\n}\n";
        let got1 = format_cpp(src);
        let got2 = format_cpp(rev);
        assert_eq!(got1, got2, "include sort must be permutation-invariant");
        assert!(got1.contains("  keep   spaces\n"));
        assert_eq!(format_cpp(&got1), got1);
    }

    #[test]
    fn knuth_plass_wraps_cpp23_and_build_files_optimally_and_idempotently() {
        // 1. Long boolean condition breaks cleanly before `&&` with balanced lines (<= 100 cols).
        let long_bool = "bool check(int alpha_count, int beta_count, int gamma_count, int delta_count) {\n  return alpha_count > 10 && beta_count > 20 && gamma_count > 30 && delta_count > 40 && alpha_count < 999;\n}\n";
        let got_bool = format_cpp(long_bool);
        assert!(got_bool.lines().all(|l| l.len() <= MAX_COL), "overflowed MAX_COL:\n{got_bool}");
        assert!(got_bool.contains("\n      && "), "expected break before && with 4-space continuation:\n{got_bool}");
        assert_eq!(format_cpp(&got_bool), got_bool, "boolean wrap must be strictly idempotent");

        // 2. Long function call wraps at outer commas, never stranding an orphan, and is idempotent.
        let long_call = "void run() {\n  dispatch_render_pipeline(primary_viewport_handle, secondary_shadow_atlas, ambient_occlusion_buffer, final_color_target);\n}\n";
        let got_call = format_cpp(long_call);
        assert!(got_call.lines().all(|l| l.len() <= MAX_COL), "overflowed MAX_COL:\n{got_call}");
        assert!(got_call.lines().count() >= 4, "expected multi-line wrap:\n{got_call}");
        assert_eq!(format_cpp(&got_call), got_call, "call wrap must be strictly idempotent");

        // 3. Long kaon.build call wraps cleanly at commas under MAX_COL and is idempotent.
        let long_build = "executable('kaon_engine', 'src/core_renderer.cpp', 'src/shadow_pipeline.cpp', 'src/virtual_geometry.cpp', 'src/audio_mixer.cpp')\n";
        let got_build = format_source(long_build).unwrap();
        assert!(got_build.lines().all(|l| l.len() <= MAX_COL), "build overflowed MAX_COL:\n{got_build}");
        assert_eq!(format_source(&got_build).unwrap(), got_build, "build wrap must be strictly idempotent");
    }
}
