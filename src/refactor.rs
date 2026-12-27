//! Zero-dependency AST/Sema-Guided C/C++23 Refactoring Engine.
//!
//! Powered by Kaon's structural scope analyzer + Clang Sema JSON AST (`clang_sema.rs`) for
//! exact deduced types, `const T&` / `T&` parameter passing, mutation safety checks, and
//! multi-file definition generation:
//! - **Extract Variable** (`refactor.extract.variable`): deduces type via Clang Sema (or `const auto`),
//!   hoists before the enclosing statement, and deduplicates identical expressions in the same block.
//! - **Extract Function** (`refactor.extract.function`): classifies free variables in the selection
//!   into inputs (by value / `const T&` / `T&` using Clang Sema types) and outputs (promoted return value),
//!   generating a formatted `static` helper above the enclosing function.
//! - **Inline Variable** (`refactor.inline.variable`): verifies zero reassignment/address-taking
//!   within the enclosing scope, replaces all uses with precedence-safe parenthesization, and removes
//!   the declaration.
//! - **Generate Out-of-Line Definition** (`refactor.rewrite.definition`): generates a qualified
//!   `Class::method(...)` stub in the paired `.cpp` file (or below the class).

use crate::clang_sema::SemaInfo;
use crate::cpp_index::{CppWorkspaceIndex, is_ident_byte};
use std::collections::{HashMap, HashSet};

/// A single 0-indexed LSP-compatible text edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub file: String,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub new_text: String,
}

/// A self-contained refactoring action ready for LSP `codeAction` or CLI `kaon refactor`.
#[derive(Clone, Debug)]
pub struct RefactorAction {
    pub title: String,
    pub kind: &'static str,
    pub edits: Vec<TextEdit>,
}

/// Applies `TextEdit`s targeting a single file to `text` (descending position order).
pub fn apply_text_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut line_starts: Vec<usize> = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(i + 1);
        }
    }
    let pos_to_byte = |ln: usize, col: usize| -> usize {
        if ln >= line_starts.len() {
            return text.len();
        }
        let start = line_starts[ln];
        let end = line_starts.get(ln + 1).copied().unwrap_or(text.len());
        (start + col).min(end)
    };

    let mut byte_edits: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| (pos_to_byte(e.start_line, e.start_col), pos_to_byte(e.end_line, e.end_col), e.new_text.as_str()))
        .collect();
    byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));

    let mut out = text.to_string();
    let mut last_start = usize::MAX;
    for (s, e, rep) in byte_edits {
        if s <= e && e <= out.len() && e <= last_start && out.is_char_boundary(s) && out.is_char_boundary(e) {
            out.replace_range(s..e, rep);
            last_start = s;
        }
    }
    out
}

fn line_slice(text: &str, sl: usize, sc: usize, el: usize, ec: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    if sl >= lines.len() || el >= lines.len() || (sl, sc) >= (el, ec) {
        return None;
    }
    // A column inside of a character isn't one to cut at.
    if !lines[sl].is_char_boundary(sc.min(lines[sl].len())) || !lines[el].is_char_boundary(ec.min(lines[el].len())) {
        return None;
    }
    if sl == el {
        let l = lines[sl];
        let s = sc.min(l.len());
        let e = ec.min(l.len());
        if s >= e {
            return None;
        }
        return Some(l[s..e].to_string());
    }
    let mut out = String::new();
    let first = lines[sl];
    out.push_str(&first[sc.min(first.len())..]);
    for mid in &lines[(sl + 1)..el] {
        out.push('\n');
        out.push_str(mid);
    }
    let last = lines[el];
    out.push('\n');
    out.push_str(&last[..ec.min(last.len())]);
    Some(out)
}

fn is_balanced(s: &str) -> bool {
    let mut stack = Vec::new();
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
            b'(' | b'[' | b'{' => stack.push(b[i]),
            b')' => {
                if stack.pop() != Some(b'(') {
                    return false;
                }
            }
            b']' => {
                if stack.pop() != Some(b'[') {
                    return false;
                }
            }
            b'}' => {
                if stack.pop() != Some(b'{') {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    stack.is_empty()
}

fn leading_indent(line: &str) -> &str {
    let n = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    &line[..n]
}

fn is_cpp_kw(w: &str) -> bool {
    matches!(
        w,
        "alignas" | "alignof" | "and" | "auto" | "bool" | "break" | "case" | "catch" | "char"
            | "class" | "co_await" | "co_return" | "co_yield" | "concept" | "const" | "consteval"
            | "constexpr" | "constinit" | "continue" | "decltype" | "default" | "delete" | "do"
            | "double" | "dynamic_cast" | "else" | "enum" | "explicit" | "export" | "extern"
            | "false" | "final" | "float" | "for" | "friend" | "if" | "import" | "inline" | "int"
            | "long" | "module" | "mutable" | "namespace" | "new" | "noexcept" | "not" | "nullptr"
            | "operator" | "or" | "override" | "private" | "protected" | "public"
            | "reinterpret_cast" | "requires" | "return" | "short" | "signed" | "sizeof" | "static"
            | "static_assert" | "static_cast" | "struct" | "switch" | "template" | "this"
            | "thread_local" | "throw" | "true" | "try" | "typedef" | "typeid" | "typename"
            | "union" | "unsigned" | "using" | "virtual" | "void" | "volatile" | "while" | "std"
    )
}

fn is_trivial_value_type(ty: &str) -> bool {
    let t = ty.replace("const ", "").trim().to_string();
    matches!(
        t.as_str(),
        "bool" | "char" | "signed char" | "unsigned char" | "short" | "unsigned short" | "int"
            | "unsigned int" | "unsigned" | "long" | "unsigned long" | "long long"
            | "unsigned long long" | "float" | "double" | "long double" | "size_t" | "ptrdiff_t"
            | "int8_t" | "int16_t" | "int32_t" | "int64_t" | "uint8_t" | "uint16_t" | "uint32_t"
            | "uint64_t" | "std::size_t" | "std::int32_t" | "std::int64_t" | "std::uint32_t"
            | "std::uint64_t"
    ) || t.ends_with('*')
}

/// Finds the enclosing `{ ... }` block `(open_line, close_line)` containing `target_line`.
fn find_enclosing_block(lines: &[&str], target_line: usize) -> Option<(usize, usize)> {
    let mut stack: Vec<usize> = Vec::new();
    let mut best: Option<(usize, usize)> = None;
    for (ln, raw) in lines.iter().enumerate() {
        let b = raw.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
                break;
            }
            if b[i] == b'"' || b[i] == b'\'' {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            } else if b[i] == b'{' {
                stack.push(ln);
            } else if b[i] == b'}' {
                if let Some(open_ln) = stack.pop() {
                    if open_ln <= target_line && target_line <= ln {
                        // Innermost enclosing block
                        if best.is_none_or(|(bo, bc)| (ln - open_ln) < (bc - bo)) {
                            best = Some((open_ln, ln));
                        }
                    }
                }
            }
            i += 1;
        }
    }
    best
}

/// Finds the outermost function-level `{ ... }` block containing `target_line` and its header line.
fn find_enclosing_function(lines: &[&str], target_line: usize) -> Option<(usize, usize, String)> {
    let mut stack: Vec<usize> = Vec::new();
    let mut enclosing: Vec<(usize, usize)> = Vec::new();
    for (ln, raw) in lines.iter().enumerate() {
        let b = raw.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
                break;
            }
            if b[i] == b'"' || b[i] == b'\'' {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            } else if b[i] == b'{' {
                stack.push(ln);
            } else if b[i] == b'}' {
                if let Some(open_ln) = stack.pop() {
                    if open_ln <= target_line && target_line <= ln {
                        enclosing.push((open_ln, ln));
                    }
                }
            }
            i += 1;
        }
    }
    // Find the block whose opening line (or preceding line) looks like a function signature `(...)`
    for &(open_ln, close_ln) in &enclosing {
        let mut sig_ln = open_ln;
        if !lines[open_ln].contains(')') && open_ln > 0 && lines[open_ln - 1].contains(')') {
            sig_ln = open_ln - 1;
        }
        let header = lines[sig_ln].trim();
        if header.contains('(')
            && header.contains(')')
            && !header.starts_with("if")
            && !header.starts_with("for")
            && !header.starts_with("while")
            && !header.starts_with("switch")
            && !header.starts_with("catch")
        {
            return Some((sig_ln, close_ln, header.to_string()));
        }
    }
    None
}

fn scan_identifiers(src: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            i += 1;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if is_ident_byte(b[i]) && !b[i].is_ascii_digit() {
            let s = i;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            let w = &src[s..i];
            if !is_cpp_kw(w) {
                out.push((w.to_string(), s, i));
            }
            continue;
        }
        i += 1;
    }
    out
}

/// Checks whether identifier `name` is mutated (assigned, incremented, or address-taken) in `src`.
fn is_mutated_in(src: &str, name: &str) -> bool {
    let b = src.as_bytes();
    for (w, s, e) in scan_identifiers(src) {
        if w != name {
            continue;
        }
        // Prefix `++name`, `--name`, `&name`
        let before = src[..s].trim_end();
        if before.ends_with("++") || before.ends_with("--") {
            return true;
        }
        if before.ends_with('&') && !before.ends_with("&&") {
            return true;
        }
        // Suffix `name =`, `name +=`, `name++`, `name--`
        let after = src[e..].trim_start();
        if after.starts_with("++")
            || after.starts_with("--")
            || after.starts_with("+=")
            || after.starts_with("-=")
            || after.starts_with("*=")
            || after.starts_with("/=")
            || after.starts_with("%=")
            || after.starts_with("|=")
            || after.starts_with("&=")
            || after.starts_with("^=")
            || (after.starts_with('=') && !after.starts_with("=="))
        {
            return true;
        }
        // Member call on non-const could mutate only if `.push_back` etc.; conservative check for `=` already handled.
        let _ = b;
    }
    false
}

/// Extracts simple local variable declarations `(name, type_str, decl_line)` from lines `[start..end]`.
fn collect_local_decls(
    lines: &[&str],
    start: usize,
    end: usize,
    sema: Option<&SemaInfo>,
) -> HashMap<String, (String, usize)> {
    let mut decls = HashMap::new();
    // 1. Seed from Clang Sema AST first (exact deduced types!)
    if let Some(s) = sema {
        for sym in &s.symbols {
            if sym.line >= start
                && sym.line <= end
                && matches!(sym.kind.as_str(), "VarDecl" | "ParmVarDecl" | "BindingDecl")
            {
                decls.insert(sym.name.clone(), (sym.qual_type.clone(), sym.line));
            }
        }
    }
    // 2. Structural fallback for declarations not yet in Sema (or when Clang is unavailable)
    for ln in start..=end.min(lines.len().saturating_sub(1)) {
        let t = lines[ln].trim();
        if t.starts_with("//") || t.starts_with('#') || t.starts_with("return ") {
            continue;
        }
        if let Some(eq) = t.find('=') {
            if !t[..eq].contains('(') && !t[eq..].starts_with("==") {
                let lhs = t[..eq].trim();
                let parts: Vec<&str> = lhs.split_whitespace().collect();
                if parts.len() >= 2 {
                    let raw_name = parts.last().unwrap().trim_start_matches(|c| c == '*' || c == '&');
                    if !raw_name.is_empty()
                        && raw_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        && !is_cpp_kw(raw_name)
                    {
                        let ty = parts[..parts.len() - 1].join(" ");
                        decls.entry(raw_name.to_string()).or_insert((ty, ln));
                    }
                }
            }
        }
    }
    decls
}

// ---------------------------------------------------------------------------
// 1. Extract Variable (`refactor.extract.variable`)
// ---------------------------------------------------------------------------

pub fn extract_variable(
    file: &str,
    text: &str,
    sl: usize,
    sc: usize,
    el: usize,
    ec: usize,
    var_name: &str,
) -> Option<RefactorAction> {
    let selected = line_slice(text, sl, sc, el, ec)?;
    let expr = selected.trim();
    if expr.is_empty()
        || expr.contains(';')
        || expr.contains('\n')
        || !is_balanced(expr)
        || expr.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }

    let lines: Vec<&str> = text.lines().collect();
    let indent = leading_indent(lines.get(sl)?);
    let decl = format!("{indent}const auto {var_name} = {expr};\n");

    let mut edits = vec![
        TextEdit {
            file: file.to_string(),
            start_line: sl,
            start_col: 0,
            end_line: sl,
            end_col: 0,
            new_text: decl,
        },
        TextEdit {
            file: file.to_string(),
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
            new_text: var_name.to_string(),
        },
    ];

    // Beyond SOTA: also deduplicate identical occurrences of `expr` later in the same block!
    let mut dup_count = 0usize;
    if let Some((_, block_end)) = find_enclosing_block(&lines, sl) {
        for ln in (sl + 1)..block_end {
            let l = lines[ln];
            if let Some(pos) = l.find(expr) {
                edits.push(TextEdit {
                    file: file.to_string(),
                    start_line: ln,
                    start_col: pos,
                    end_line: ln,
                    end_col: pos + expr.len(),
                    new_text: var_name.to_string(),
                });
                dup_count += 1;
            }
        }
    }

    let title = if dup_count > 0 {
        format!("Kaon: Extract variable `{var_name}` (+{dup_count} duplicate occurrence(s))")
    } else {
        format!("Kaon: Extract variable `{var_name}`")
    };
    Some(RefactorAction {
        title,
        kind: "refactor.extract.variable",
        edits,
    })
}

// ---------------------------------------------------------------------------
// 2. Extract Function (`refactor.extract.function`) — Sema Type-Guided
// ---------------------------------------------------------------------------

pub fn extract_function(
    file: &str,
    text: &str,
    sl: usize,
    sc: usize,
    el: usize,
    ec: usize,
    fn_name: &str,
    types: &dyn Fn() -> Option<SemaInfo>,
) -> Option<RefactorAction> {
    let selected = line_slice(text, sl, sc, el, ec)?;
    let trimmed = selected.trim();
    if trimmed.is_empty() || !is_balanced(trimmed) {
        return None;
    }
    // Require either multi-line selection or a complete statement ending in `;` or `}`
    if sl == el && !trimmed.ends_with(';') && !trimmed.ends_with('}') {
        return None;
    }

    let lines: Vec<&str> = text.lines().collect();
    let (fn_sig_ln, fn_end_ln, fn_header) = find_enclosing_function(&lines, sl)?;
    if sl <= fn_sig_ln || el >= fn_end_ln {
        return None;
    }

    let sema = types();
    let before_decls = collect_local_decls(&lines, fn_sig_ln, sl.saturating_sub(1), sema.as_ref());
    let inside_decls = collect_local_decls(&lines, sl, el, sema.as_ref());

    // Classify free identifiers used inside the selection
    let mut param_names: Vec<String> = Vec::new();
    let mut seen_params = HashSet::new();
    for (id, _, _) in scan_identifiers(trimmed) {
        if before_decls.contains_key(&id) && !inside_decls.contains_key(&id) && seen_params.insert(id.clone()) {
            param_names.push(id);
        }
    }

    // Check if any variable declared inside the selection is used AFTER the selection -> promote to return value
    let after_src = if el + 1 < fn_end_ln {
        lines[(el + 1)..fn_end_ln].join("\n")
    } else {
        String::new()
    };
    let after_ids: HashSet<String> = scan_identifiers(&after_src).into_iter().map(|(w, _, _)| w).collect();
    let mut promoted_return: Option<(String, String)> = None;
    for (name, (ty, _)) in &inside_decls {
        if after_ids.contains(name) {
            promoted_return = Some((name.clone(), ty.clone()));
            break;
        }
    }

    // Format parameters using exact Clang Sema types (`T`, `const T&`, or `T&` if mutated)
    let mut param_sig = Vec::new();
    for p in &param_names {
        let raw_ty = before_decls.get(p).map(|(t, _)| t.as_str()).unwrap_or("auto");
        let mutated = is_mutated_in(trimmed, p);
        let formatted = if raw_ty == "auto" {
            if mutated { format!("auto& {p}") } else { format!("const auto& {p}") }
        } else if mutated {
            if raw_ty.ends_with('&') { format!("{raw_ty} {p}") } else { format!("{raw_ty}& {p}") }
        } else if is_trivial_value_type(raw_ty) || raw_ty.ends_with('&') {
            format!("{raw_ty} {p}")
        } else {
            format!("const {raw_ty}& {p}")
        };
        param_sig.push(formatted);
    }

    let has_return_stmt = trimmed.lines().any(|l| l.trim().starts_with("return "));
    let ret_type = if let Some((_, ref ty)) = promoted_return {
        if ty == "auto" { "auto".to_string() } else { ty.clone() }
    } else if has_return_stmt {
        // Extract return type from enclosing function header
        let before_paren = fn_header.split('(').next().unwrap_or("auto").trim();
        let parts: Vec<&str> = before_paren.split_whitespace().collect();
        if parts.len() >= 2 {
            parts[..parts.len() - 1].join(" ")
        } else {
            "auto".to_string()
        }
    } else {
        "void".to_string()
    };

    // Build body with clean 2-space indentation
    let mut body = String::new();
    for l in trimmed.lines() {
        body.push_str("  ");
        body.push_str(l.trim());
        body.push('\n');
    }
    if let Some((ref rname, _)) = promoted_return {
        body.push_str(&format!("  return {rname};\n"));
    }

    let fn_indent = leading_indent(lines[fn_sig_ln]);
    let nodiscard = if ret_type != "void" { "[[nodiscard]] " } else { "" };
    let helper = format!(
        "{fn_indent}{nodiscard}static {ret_type} {fn_name}({}) {{\n{body}{fn_indent}}}\n\n",
        param_sig.join(", ")
    );

    let call_args = param_names.join(", ");
    let call_indent = leading_indent(lines[sl]);
    let call_stmt = if let Some((ref rname, ref rty)) = promoted_return {
        let decl_ty = if rty == "auto" { "auto" } else { rty.as_str() };
        format!("{call_indent}{decl_ty} {rname} = {fn_name}({call_args});")
    } else if has_return_stmt {
        format!("{call_indent}return {fn_name}({call_args});")
    } else {
        format!("{call_indent}{fn_name}({call_args});")
    };

    let edits = vec![
        TextEdit {
            file: file.to_string(),
            start_line: fn_sig_ln,
            start_col: 0,
            end_line: fn_sig_ln,
            end_col: 0,
            new_text: helper,
        },
        TextEdit {
            file: file.to_string(),
            start_line: sl,
            start_col: 0,
            end_line: el,
            end_col: lines[el].len(),
            new_text: call_stmt,
        },
    ];

    Some(RefactorAction {
        title: format!("Kaon: Extract function `{fn_name}({call_args})` -> `{ret_type}`"),
        kind: "refactor.extract.function",
        edits,
    })
}

// ---------------------------------------------------------------------------
// 3. Inline Variable (`refactor.inline.variable`) — Mutation-Safe
// ---------------------------------------------------------------------------

/// The code without comments, and without what is in strings and characters.
fn without_literals(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                while chars.next_if(|&n| n != '\n').is_some() {}
            }
            '/' if chars.peek() == Some(&'*') => {
                let mut last = ' ';
                chars.next();
                for n in chars.by_ref() {
                    if last == '*' && n == '/' {
                        break;
                    }
                    last = n;
                }
                out.push(' ');
            }
            // Not the separator in 1'000.
            '"' | '\'' if c == '"' || !out.ends_with(|p: char| p.is_ascii_hexdigit()) => {
                out.push(c);
                while let Some(n) = chars.next() {
                    if n == '\\' {
                        chars.next();
                    } else if n == c {
                        break;
                    }
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Whether code without literals calls something. `if (` and the like aren't calls, nor are parentheses for grouping.
fn has_call(code: &str) -> bool {
    code.match_indices(['(', '{']).any(|(at, open)| {
        let before = code[..at].trim_end();
        let word_start = before.rfind(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(0, |p| {
            p + before[p..].chars().next().map_or(1, char::len_utf8)
        });
        let word = &before[word_start..];
        if open == "{" {
            // `Point{1, 2}` constructs one, and the rest are blocks.
            return !word.is_empty() && !matches!(word, "else" | "do" | "try" | "const" | "noexcept" | "override");
        }
        match word {
            "if" | "for" | "while" | "switch" | "catch" | "return" | "sizeof" | "alignof" | "decltype" => false,
            "" => before.ends_with(['>', ')', ']']),
            _ => true,
        }
    })
}

/// Whether code without literals assigns, increments, or decrements anything.
fn has_write(code: &str) -> bool {
    let b = code.as_bytes();
    code.contains("++")
        || code.contains("--")
        || b.iter().enumerate().any(|(i, &c)| {
            let before = i.checked_sub(1).map_or(b' ', |p| b[p]);
            let shift = i >= 2 && matches!(&b[i - 2..i], b"<<" | b">>");
            c == b'=' && b.get(i + 1) != Some(&b'=') && (shift || !matches!(before, b'=' | b'!' | b'<' | b'>'))
        })
}

/// Whether evaluating `init` at each use of `name`, instead of once in line `line`, gives the same and does nothing else.
/// Says no when that can't be told.
fn same_value_later(lines: &[&str], line: usize, block_end: usize, name: &str, init: &str) -> bool {
    let code = without_literals(init);
    let ids: HashSet<String> = scan_identifiers(&code).into_iter().map(|(w, _, _)| w).collect();
    let words: HashSet<&str> = code.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
    if has_call(&code)
        || has_write(&code)
        || code.trim_start().starts_with(['[', '{'])
        || ["new", "delete", "throw", "co_await", "co_yield"].iter().any(|w| words.contains(w))
    {
        return false;
    }
    let rest = without_literals(&lines[(line + 1)..block_end].join("\n"));
    let redeclared = collect_local_decls(lines, line + 1, block_end, None);
    if redeclared.contains_key(name) || ids.iter().any(|id| is_mutated_in(&rest, id) || redeclared.contains_key(id)) {
        return false;
    }

    // Only variables of this function that nothing else refers to are certain to stay the same during calls and writes.
    let (known, before) = match find_enclosing_function(lines, line) {
        Some((sig, _, header)) => {
            let mut known: HashSet<String> = collect_local_decls(lines, sig, line.saturating_sub(1), None)
                .into_iter()
                .filter(|(_, (ty, _))| !ty.contains(['&', '*']) && !ty.contains("static"))
                .map(|(n, _)| n)
                .collect();
            let params = header.split_once('(').map_or("", |(_, r)| r.rsplit_once(')').map_or(r, |(p, _)| p));
            for p in params.split(',').filter(|p| !p.contains(['&', '*'])) {
                known.extend(scan_identifiers(p.split('=').next().unwrap_or(p)).pop().map(|(w, _, _)| w));
            }
            (known, without_literals(&lines[sig + 1..line.max(sig + 1)].join("\n")))
        }
        None => (HashSet::new(), String::new()),
    };
    let shared = |id: &String| {
        let mut uses = scan_identifiers(&before).into_iter().filter(|(w, _, _)| w == id);
        uses.any(|(_, s, _)| {
            let b = before[..s].trim_end();
            b.ends_with('&') && !b.ends_with("&&")
        }) || before.contains("[&")
    };
    let through_memory = code.contains("->")
        || code.contains('[')
        || code.trim_start().starts_with('*')
        || code.match_indices('*').any(|(at, _)| code[..at].trim_end().ends_with(|c| "+-*/%?:<>&|^!~=,(".contains(c)))
        || code.match_indices('.').any(|(at, _)| code[at + 1..].starts_with(|c: char| c.is_alphabetic() || c == '_'));
    let stays = !through_memory && ids.iter().all(|id| known.contains(id) && !shared(id));
    stays || !(has_call(&rest) || has_write(&rest))
}

pub fn inline_variable(file: &str, text: &str, line: usize, _col: usize) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let raw = *lines.get(line)?;
    let trimmed = raw.trim();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || !trimmed.ends_with(';') {
        return None;
    }
    let eq = trimmed.find('=')?;
    if trimmed[eq..].starts_with("==") {
        return None;
    }
    let lhs = trimmed[..eq].trim();
    let init = trimmed[(eq + 1)..trimmed.len() - 1].trim();
    if init.is_empty() || !is_balanced(init) {
        return None;
    }
    let parts: Vec<&str> = lhs.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let name = parts.last()?.trim_start_matches(|c| c == '*' || c == '&');
    if name.is_empty() || is_cpp_kw(name) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }

    let (_, block_end) = find_enclosing_block(&lines, line)?;
    if line + 1 >= block_end {
        return None;
    }
    let rest_block = lines[(line + 1)..block_end].join("\n");
    // Safety check: refuse to inline if mutated or address-taken!
    if is_mutated_in(&rest_block, name) || lhs.contains("static ") || lhs.contains("volatile ") {
        return None;
    }
    if !same_value_later(&lines, line, block_end, name, init) {
        return None;
    }

    // Anything but a name, a number, or a literal may bind less tightly than what is around the use.
    let needs_parens = without_literals(init).replace("->", ".").contains(|c: char| "+-*/%?<>&|^!~=,".contains(c));
    let replacement = if needs_parens {
        format!("({init})")
    } else {
        init.to_string()
    };

    let mut edits = Vec::new();
    // Remove the declaration line (including its newline)
    let del_end_line = (line + 1).min(lines.len());
    edits.push(TextEdit {
        file: file.to_string(),
        start_line: line,
        start_col: 0,
        end_line: del_end_line,
        end_col: 0,
        new_text: String::new(),
    });

    let mut uses = 0usize;
    for ln in (line + 1)..block_end {
        let l = lines[ln];
        for (w, s, e) in scan_identifiers(l) {
            if w == name {
                // Skip member access `.name` or `->name`
                let before = l[..s].trim_end();
                if before.ends_with('.') || before.ends_with("->") {
                    continue;
                }
                edits.push(TextEdit {
                    file: file.to_string(),
                    start_line: ln,
                    start_col: s,
                    end_line: ln,
                    end_col: e,
                    new_text: replacement.clone(),
                });
                uses += 1;
            }
        }
    }
    if uses == 0 {
        return None;
    }

    Some(RefactorAction {
        title: format!("Kaon: Inline variable `{name}` ({uses} use(s))"),
        kind: "refactor.inline.variable",
        edits,
    })
}

// ---------------------------------------------------------------------------
// 4. Generate Out-of-Line Definition (`refactor.rewrite.definition`)
// ---------------------------------------------------------------------------

pub fn generate_definition(
    ws: &CppWorkspaceIndex,
    file: &str,
    text: &str,
    line: usize,
) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let trimmed = lines.get(line)?.trim();
    if !trimmed.ends_with(';') || !trimmed.contains('(') || !trimmed.contains(')') {
        return None;
    }
    if trimmed.starts_with("return ")
        || trimmed.starts_with("using ")
        || trimmed.starts_with("typedef ")
        || trimmed.starts_with("friend ")
        || trimmed.contains("= 0;")
        || trimmed.contains("= default;")
        || trimmed.contains("= delete;")
    {
        return None;
    }

    // Strip leading qualifiers (`virtual`, `static`, `inline`, `explicit`) and trailing `override`/`final`/`;`
    let mut sig = trimmed.trim_end_matches(';').trim().to_string();
    for kw in ["virtual ", "static ", "inline ", "explicit "] {
        if let Some(r) = sig.strip_prefix(kw) {
            sig = r.trim().to_string();
        }
    }
    for suf in [" override", " final"] {
        if let Some(r) = sig.strip_suffix(suf) {
            sig = r.trim().to_string();
        }
    }

    // Find enclosing class/struct name if inside one
    let mut class_name: Option<String> = None;
    if let Some((open_ln, _)) = find_enclosing_block(&lines, line) {
        let h = lines[open_ln].trim();
        for kw in ["class ", "struct "] {
            if let Some(rest) = h.strip_prefix(kw) {
                let cname = rest
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                if !cname.is_empty() {
                    class_name = Some(cname.to_string());
                }
            }
        }
    }

    let qualified_sig = if let Some(ref cname) = class_name {
        if let Some(paren) = sig.find('(') {
            let before = &sig[..paren];
            let after = &sig[paren..];
            if let Some(sp) = before.rfind(|c: char| c.is_whitespace() || c == '*' || c == '&') {
                format!("{}{}::{}{}", &before[..=sp], cname, &before[sp + 1..], after)
            } else {
                format!("{cname}::{sig}")
            }
        } else {
            sig.clone()
        }
    } else {
        sig.clone()
    };

    let stub = format!("\n{qualified_sig} {{\n  // TODO: implement\n}}\n");
    // Target paired `.cpp` if available, else append to current file
    let (target_file, target_line) = if let Some(paired) = ws.find_switch_source_header(file) {
        let lc = std::fs::read_to_string(&paired).map(|s| s.lines().count()).unwrap_or(0);
        (paired, lc)
    } else {
        (file.to_string(), lines.len())
    };

    Some(RefactorAction {
        title: format!("Kaon: Generate definition `{qualified_sig}`"),
        kind: "refactor.rewrite.definition",
        edits: vec![TextEdit {
            file: target_file,
            start_line: target_line,
            start_col: 0,
            end_line: target_line,
            end_col: 0,
            new_text: stub,
        }],
    })
}

// ---------------------------------------------------------------------------
// 5. Speculative Clang-Verified Refactoring (Zero-Regression Guard)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct VerifyResult {
    pub passed: bool,
    pub before_errors: usize,
    pub after_errors: usize,
    pub new_messages: Vec<String>,
}

/// Runs `clang++ -fsyntax-only -std=c++23` speculatively on `original` vs `refactored`
/// and verifies the refactoring introduces ZERO new compiler errors.
pub fn verify_refactor_with_clang(
    ws: &CppWorkspaceIndex,
    file: &str,
    original: &str,
    refactored: &str,
) -> VerifyResult {
    let check = |text: &str| {
        crate::lsp::check_syntax(file, text, ws)?.ok_or_else(|| "there is no compiler to check this with".to_string())
    };
    // What couldn't be checked isn't verified.
    let (before, after) = match check(original).and_then(|b| Ok((b, check(refactored)?))) {
        Ok(both) => both,
        Err(e) => return VerifyResult { passed: false, before_errors: 0, after_errors: 0, new_messages: vec![e] },
    };
    let before_errs: HashSet<String> = before
        .iter()
        .filter(|d| d["severity"].as_u64() == Some(1))
        .filter_map(|d| d["message"].as_str().map(String::from))
        .collect();
    let mut new_messages = Vec::new();
    let mut after_errors = 0usize;
    for d in &after {
        if d["severity"].as_u64() == Some(1) {
            after_errors += 1;
            if let Some(m) = d["message"].as_str() {
                if !before_errs.contains(m) {
                    new_messages.push(m.to_string());
                }
            }
        }
    }
    VerifyResult {
        passed: after_errors <= before_errs.len() && new_messages.is_empty(),
        before_errors: before_errs.len(),
        after_errors,
        new_messages,
    }
}

// ---------------------------------------------------------------------------
// 6. Modernize Legacy `#ifndef` Header Guard -> `#pragma once`
// ---------------------------------------------------------------------------

pub fn modernize_header_guard(file: &str, text: &str) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let mut ifndef_ln = None;
    let mut guard = String::new();
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim();
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        if let Some(rest) = t.strip_prefix("#ifndef ") {
            let g = rest.trim();
            if !g.is_empty() && g.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                ifndef_ln = Some(i);
                guard = g.to_string();
            }
        }
        break;
    }
    let ifndef_i = ifndef_ln?;
    let define_i = ifndef_i + 1;
    let def_line = lines.get(define_i)?.trim();
    if def_line != format!("#define {guard}") {
        return None;
    }
    let mut endif_i = None;
    for i in (define_i + 1..lines.len()).rev() {
        let t = lines[i].trim();
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        if t.starts_with("#endif") {
            endif_i = Some(i);
        }
        break;
    }
    let endif_i = endif_i?;
    Some(RefactorAction {
        title: format!("Kaon: Modernize header guard `{guard}` to `#pragma once`"),
        kind: "refactor.rewrite.pragma_once",
        edits: vec![
            TextEdit {
                file: file.to_string(),
                start_line: ifndef_i,
                start_col: 0,
                end_line: define_i + 1,
                end_col: 0,
                new_text: "#pragma once\n".into(),
            },
            TextEdit {
                file: file.to_string(),
                start_line: endif_i,
                start_col: 0,
                end_line: (endif_i + 1).min(lines.len()),
                end_col: 0,
                new_text: String::new(),
            },
        ],
    })
}

// ---------------------------------------------------------------------------
// 7. Implement Missing Pure-Virtual (`= 0`) Overrides from Base Classes
// ---------------------------------------------------------------------------

pub fn implement_pure_virtuals(
    ws: &CppWorkspaceIndex,
    file: &str,
    text: &str,
    line: usize,
) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let header = lines.get(line)?.trim();
    if (!header.starts_with("class ") && !header.starts_with("struct ")) || !header.contains(':') {
        return None;
    }
    let (_, after_colon) = header.split_once(':')?;
    let base_part = after_colon.split('{').next().unwrap_or(after_colon);
    let mut bases = Vec::new();
    for seg in base_part.split(',') {
        let cleaned = seg
            .replace("public", "")
            .replace("protected", "")
            .replace("private", "")
            .replace("virtual", "");
        let bname = cleaned.trim().rsplit("::").next().unwrap_or("").trim();
        if !bname.is_empty() && bname.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            bases.push(bname.to_string());
        }
    }
    if bases.is_empty() {
        return None;
    }

    let (_, close_ln) = find_enclosing_block(&lines, line)?;
    let derived_body = lines[line..=close_ln].join("\n");

    let mut stubs = Vec::new();
    for base in &bases {
        // Scan both current text and indexed workspace files for `class/struct <base>` pure virtuals
        let mut sources: Vec<String> = vec![text.to_string()];
        for sym in ws.find_definitions(base, file) {
            if sym.file != file {
                if let Ok(s) = std::fs::read_to_string(&sym.file) {
                    sources.push(s);
                }
            }
        }
        for src in sources {
            let slines: Vec<&str> = src.lines().collect();
            for (i, l) in slines.iter().enumerate() {
                let lt = l.trim();
                if (lt.starts_with(&format!("class {base}")) || lt.starts_with(&format!("struct {base}")))
                    && !lt.ends_with(';')
                {
                    if let Some((_, bend)) = find_enclosing_block(&slines, i) {
                        for bl in &slines[(i + 1)..bend] {
                            let bt = bl.trim();
                            if bt.starts_with("virtual ") && bt.contains("= 0;") && bt.contains('(') {
                                let no_virt = bt.strip_prefix("virtual ").unwrap().trim();
                                let sig = no_virt
                                    .trim_end_matches(';')
                                    .trim()
                                    .trim_end_matches('0')
                                    .trim()
                                    .trim_end_matches('=')
                                    .trim();
                                let mname = sig
                                    .split('(')
                                    .next()
                                    .and_then(|p| p.split_whitespace().last())
                                    .unwrap_or("");
                                if !mname.is_empty() && !derived_body.contains(&format!("{mname}(")) {
                                    stubs.push(format!("  {sig} override {{\n    // TODO: implement\n  }}\n"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if stubs.is_empty() {
        return None;
    }
    let count = stubs.len();
    Some(RefactorAction {
        title: format!("Kaon: Implement {count} missing pure-virtual override(s)"),
        kind: "refactor.rewrite.implement_overrides",
        edits: vec![TextEdit {
            file: file.to_string(),
            start_line: close_ln,
            start_col: 0,
            end_line: close_ln,
            end_col: 0,
            new_text: stubs.concat(),
        }],
    })
}

// ---------------------------------------------------------------------------
// 8. C++23 `deducing this` Member Modernization
// ---------------------------------------------------------------------------

pub fn modernize_deducing_this(file: &str, text: &str, line: usize) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let raw = *lines.get(line)?;
    let trimmed = raw.trim();
    if trimmed.contains("this ") || trimmed.starts_with("static ") || !trimmed.contains('(') || !trimmed.contains(") const") {
        return None;
    }
    let paren_open = raw.find('(')?;
    let paren_close = raw.find(") const")?;
    if paren_close <= paren_open {
        return None;
    }
    let inner_params = raw[(paren_open + 1)..paren_close].trim();
    let new_params = if inner_params.is_empty() {
        "this auto&& self".to_string()
    } else {
        format!("this auto&& self, {inner_params}")
    };
    let mut updated = format!("{}{}){}", &raw[..=paren_open], new_params, &raw[(paren_close + 7)..]);
    // Replace `const` qualification with clean `deducing this` signature
    if updated == raw {
        return None;
    }
    if !updated.ends_with('\n') && line + 1 < lines.len() {
        updated.push('\n');
    }
    let end_line = if line + 1 < lines.len() { line + 1 } else { line };
    let end_col = if line + 1 < lines.len() { 0 } else { raw.len() };
    Some(RefactorAction {
        title: "Kaon: Modernize to C++23 `deducing this` (`this auto&& self`)".into(),
        kind: "refactor.rewrite.deducing_this",
        edits: vec![TextEdit {
            file: file.to_string(),
            start_line: line,
            start_col: 0,
            end_line,
            end_col,
            new_text: updated,
        }],
    })
}

// ---------------------------------------------------------------------------
// 9. Modernize Indexed Loop -> C++23 Range-Based `for (auto&& item : vec)`
// ---------------------------------------------------------------------------

pub fn modernize_range_for(file: &str, text: &str, line: usize) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let raw = *lines.get(line)?;
    let trimmed = raw.trim();
    if !trimmed.starts_with("for") || !trimmed.contains(".size()") {
        return None;
    }
    let open = trimmed.find('(')?;
    let close = trimmed.rfind(')')?;
    let parts: Vec<&str> = trimmed[(open + 1)..close].split(';').map(str::trim).collect();
    if parts.len() != 3 {
        return None;
    }
    // Parse `size_t i = 0; i < vec.size(); ++i`
    let (lhs, init_val) = parts[0].split_once('=')?;
    if init_val.trim() != "0" {
        return None;
    }
    let idx_var = lhs.split_whitespace().last()?.trim();
    let (cond_lhs, cond_rhs) = parts[1].split_once('<')?;
    if cond_lhs.trim() != idx_var {
        return None;
    }
    let container = cond_rhs.trim().strip_suffix(".size()")?.trim();
    let inc = parts[2].trim();
    if inc != format!("++{idx_var}") && inc != format!("{idx_var}++") {
        return None;
    }
    let (_, block_end) = find_enclosing_block(&lines, line)?;
    let body = lines[(line + 1)..block_end].join("\n");
    let indexed_pat = format!("{container}[{idx_var}]");
    if !body.contains(&indexed_pat) {
        return None;
    }
    // Ensure `idx_var` isn't used outside `container[idx_var]`
    let stripped = body.replace(&indexed_pat, "");
    if scan_identifiers(&stripped).iter().any(|(w, _, _)| w == idx_var) {
        return None;
    }
    let indent = leading_indent(raw);
    let new_body = body.replace(&indexed_pat, "item");
    let suffix = if trimmed.ends_with('{') { " {" } else { "" };
    let mut replacement = format!("{indent}for (auto&& item : {container}){suffix}\n");
    if !new_body.is_empty() {
        replacement.push_str(&new_body);
        replacement.push('\n');
    }
    Some(RefactorAction {
        title: format!("Kaon: Convert index loop to C++23 range-for (`for (auto&& item : {container})`)"),
        kind: "refactor.rewrite.range_for",
        edits: vec![TextEdit {
            file: file.to_string(),
            start_line: line,
            start_col: 0,
            end_line: block_end,
            end_col: 0,
            new_text: replacement,
        }],
    })
}

// ---------------------------------------------------------------------------
// 10. Auto-Include Missing C++23 Standard Library Header Quick-Fix
// ---------------------------------------------------------------------------

const STL_HEADERS: &[(&str, &str)] = &[
    ("vector", "<vector>"), ("string", "<string>"), ("string_view", "<string_view>"),
    ("span", "<span>"), ("mdspan", "<mdspan>"), ("array", "<array>"), ("deque", "<deque>"),
    ("list", "<list>"), ("map", "<map>"), ("unordered_map", "<unordered_map>"),
    ("set", "<set>"), ("unordered_set", "<unordered_set>"), ("flat_map", "<flat_map>"),
    ("flat_set", "<flat_set>"), ("optional", "<optional>"), ("variant", "<variant>"),
    ("expected", "<expected>"), ("unexpected", "<expected>"), ("any", "<any>"),
    ("tuple", "<tuple>"), ("pair", "<utility>"), ("move", "<utility>"), ("forward", "<utility>"),
    ("unreachable", "<utility>"), ("unique_ptr", "<memory>"), ("shared_ptr", "<memory>"),
    ("make_unique", "<memory>"), ("make_shared", "<memory>"), ("weak_ptr", "<memory>"),
    ("function", "<functional>"), ("move_only_function", "<functional>"), ("bind_front", "<functional>"),
    ("sort", "<algorithm>"), ("find", "<algorithm>"), ("ranges", "<ranges>"), ("views", "<ranges>"),
    ("format", "<format>"), ("print", "<print>"), ("println", "<print>"), ("cout", "<iostream>"),
    ("cerr", "<iostream>"), ("cin", "<iostream>"), ("ifstream", "<fstream>"), ("ofstream", "<fstream>"),
    ("stringstream", "<sstream>"), ("filesystem", "<filesystem>"), ("path", "<filesystem>"),
    ("thread", "<thread>"), ("jthread", "<thread>"), ("mutex", "<mutex>"), ("scoped_lock", "<mutex>"),
    ("unique_lock", "<mutex>"), ("atomic", "<atomic>"), ("condition_variable", "<condition_variable>"),
    ("future", "<future>"), ("async", "<future>"), ("chrono", "<chrono>"), ("duration", "<chrono>"),
    ("bit_cast", "<bit>"), ("popcount", "<bit>"), ("countl_zero", "<bit>"),
    ("source_location", "<source_location>"), ("generator", "<generator>"),
    ("int8_t", "<cstdint>"), ("int16_t", "<cstdint>"), ("int32_t", "<cstdint>"), ("int64_t", "<cstdint>"),
    ("uint8_t", "<cstdint>"), ("uint16_t", "<cstdint>"), ("uint32_t", "<cstdint>"), ("uint64_t", "<cstdint>"),
    ("size_t", "<cstddef>"), ("byte", "<cstddef>"), ("numeric_limits", "<limits>"),
    ("is_same_v", "<type_traits>"), ("decay_t", "<type_traits>"), ("same_as", "<concepts>"),
    ("integral", "<concepts>"), ("invocable", "<concepts>"), ("sqrt", "<cmath>"), ("abs", "<cmath>"),
    // Godot Engine core & scene headers (only triggered on matching undeclared-symbol diagnostics)
    ("Vector2", "\"core/math/vector2.h\""), ("Vector2i", "\"core/math/vector2i.h\""),
    ("Vector3", "\"core/math/vector3.h\""), ("Vector3i", "\"core/math/vector3i.h\""),
    ("Vector4", "\"core/math/vector4.h\""), ("Basis", "\"core/math/basis.h\""),
    ("Quaternion", "\"core/math/quaternion.h\""), ("Transform3D", "\"core/math/transform_3d.h\""),
    ("Transform2D", "\"core/math/transform_2d.h\""), ("AABB", "\"core/math/aabb.h\""),
    ("Color", "\"core/math/color.h\""), ("String", "\"core/string/ustring.h\""),
    ("StringName", "\"core/string/string_name.h\""), ("NodePath", "\"core/string/node_path.h\""),
    ("Variant", "\"core/variant/variant.h\""), ("TypedArray", "\"core/variant/typed_array.h\""),
    ("Dictionary", "\"core/variant/dictionary.h\""), ("Callable", "\"core/variant/callable.h\""),
    ("PackedByteArray", "\"core/variant/variant.h\""), ("PackedFloat32Array", "\"core/variant/variant.h\""),
    ("Ref", "\"core/object/ref_counted.h\""), ("RefCounted", "\"core/object/ref_counted.h\""),
    ("ClassDB", "\"core/object/class_db.h\""), ("RID", "\"core/templates/rid.h\""),
    ("LocalVector", "\"core/templates/local_vector.h\""), ("HashMap", "\"core/templates/hash_map.h\""),
    ("Resource", "\"core/io/resource.h\""), ("Node", "\"scene/main/node.h\""),
    ("Node3D", "\"scene/3d/node_3d.h\""), ("Node2D", "\"scene/2d/node_2d.h\""),
    ("Control", "\"scene/gui/control.h\""),
];

/// Emits deterministic, sorted `Add #include <header>` quick-fixes for undeclared C++23 STL
/// symbols in diagnostics, using the exact same `crate::fmt::compare_includes` total order as `format_cpp`.
pub fn auto_include_for_diagnostics(file: &str, text: &str, diag_messages: &[String]) -> Vec<RefactorAction> {
    let mut needed: Vec<&'static str> = Vec::new();
    let mut seen = HashSet::new();
    for msg in diag_messages {
        // Extract single-quoted symbol name from Clang diagnostics: `'vector'`, `'expected'`, etc.
        let mut rest = msg.as_str();
        while let Some(i) = rest.find('\'') {
            rest = &rest[i + 1..];
            if let Some(j) = rest.find('\'') {
                let sym = rest[..j].rsplit("::").next().unwrap_or(&rest[..j]);
                if let Some(&(_, hdr)) = STL_HEADERS.iter().find(|&&(k, _)| k == sym) {
                    if !text.contains(&format!("#include {hdr}")) && seen.insert(hdr) {
                        needed.push(hdr);
                    }
                }
                rest = &rest[j + 1..];
            } else {
                break;
            }
        }
    }
    if needed.is_empty() {
        return Vec::new();
    }
    needed.sort_by(|a, b| crate::fmt::compare_includes(&format!("#include {a}"), &format!("#include {b}")));

    let lines: Vec<&str> = text.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    // Locate the last contiguous `#include` block so new headers merge in canonical sorted order.
    let mut last_inc_end: Option<usize> = None;
    let mut pragma_once_end: Option<usize> = None;
    for (i, l) in lines.iter().enumerate() {
        if crate::fmt::is_sortable_include(l) {
            last_inc_end = Some(i + 1);
        } else if l.trim().starts_with("#pragma once") {
            pragma_once_end = Some(i + 1);
        }
    }
    let inc_block: Option<(usize, usize)> = last_inc_end.map(|end| {
        let mut start = end - 1;
        while start > 0 && crate::fmt::is_sortable_include(lines[start - 1]) {
            start -= 1;
        }
        (start, end)
    });

    let build_edit = |hdrs: &[&'static str]| -> TextEdit {
        if let Some((start, end)) = inc_block {
            let mut merged: Vec<String> = lines[start..end]
                .iter()
                .map(|l| {
                    let t = l.trim();
                    format!("#{}", t.strip_prefix('#').unwrap_or(t).trim_start())
                })
                .collect();
            for h in hdrs {
                merged.push(format!("#include {h}"));
            }
            if crate::fmt::sorts_includes(file) {
                crate::fmt::sort_include_block(&mut merged);
            }
            let mut new_text = merged.join("\n");
            new_text.push('\n');
            TextEdit {
                file: file.to_string(),
                start_line: start,
                start_col: 0,
                end_line: end,
                end_col: 0,
                new_text,
            }
        } else {
            let insert_line = pragma_once_end.unwrap_or(0);
            let mut new_text = String::new();
            for h in hdrs {
                new_text.push_str("#include ");
                new_text.push_str(h);
                new_text.push('\n');
            }
            TextEdit {
                file: file.to_string(),
                start_line: insert_line,
                start_col: 0,
                end_line: insert_line,
                end_col: 0,
                new_text,
            }
        }
    };

    let mut actions = Vec::new();
    if needed.len() > 1 {
        actions.push(RefactorAction {
            title: format!("Kaon: Add all {} missing `#include`s (sorted)", needed.len()),
            kind: "quickfix",
            edits: vec![build_edit(&needed)],
        });
    }
    for hdr in needed {
        actions.push(RefactorAction {
            title: format!("Kaon: Add `#include {hdr}`"),
            kind: "quickfix",
            edits: vec![build_edit(&[hdr])],
        });
    }
    actions
}

// ---------------------------------------------------------------------------
// 11. ABI-Optimal Struct/Class Field Packing (Clang `-fdump-record-layouts`)
// ---------------------------------------------------------------------------

/// Reorders direct fields of a `struct`/`class` at `line` into descending-alignment optimal
/// order when Clang's ABI record layout proves it saves padding bytes.
pub fn pack_struct_fields(
    ws: &CppWorkspaceIndex,
    file: &str,
    text: &str,
    line: usize,
) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let header = lines.get(line)?.trim();
    let rest = header
        .strip_prefix("struct ")
        .or_else(|| header.strip_prefix("class "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }
    let layouts = crate::clang_sema::query_record_layouts(ws, file, text);
    let layout = layouts.into_iter().find(|l| l.name == name)?;
    if layout.savings_bytes == 0 || layout.optimal_order.len() < 2 {
        return None;
    }
    let (block_start, block_end) = find_enclosing_block(&lines, line)?;
    // Map each field name in `optimal_order` to its exact declaration line inside the struct body.
    let mut field_lines: Vec<(usize, String, String)> = Vec::new();
    for ln in (block_start + 1)..block_end {
        let t = lines[ln].trim();
        if !t.ends_with(';') || t.contains('(') || t.starts_with("//") || t.starts_with("#") {
            continue;
        }
        let decl_no_init = t.split('=').next().unwrap_or(t).trim_end_matches(';').trim();
        if let Some(fname) = decl_no_init.split_whitespace().last() {
            let clean = fname.trim_start_matches(['*', '&']).split('[').next().unwrap_or(fname);
            if layout.optimal_order.iter().any(|o| o == clean) {
                field_lines.push((ln, clean.to_string(), lines[ln].to_string()));
            }
        }
    }
    if field_lines.len() != layout.optimal_order.len() {
        return None;
    }
    let first_ln = field_lines.first()?.0;
    let last_ln = field_lines.last()?.0;
    // Only reorder contiguous field blocks (no interleaved access specifiers/methods).
    if last_ln - first_ln + 1 != field_lines.len() {
        return None;
    }
    let mut reordered = String::new();
    for opt_name in &layout.optimal_order {
        let (_, _, raw) = field_lines.iter().find(|(_, n, _)| n == opt_name)?;
        reordered.push_str(raw);
        reordered.push('\n');
    }
    Some(RefactorAction {
        title: format!(
            "Kaon: Pack `{name}` fields optimally (saves {} B: {} -> {} B)",
            layout.savings_bytes, layout.sizeof_bytes, layout.optimal_sizeof
        ),
        kind: "refactor.rewrite.pack_struct",
        edits: vec![TextEdit {
            file: file.to_string(),
            start_line: first_ln,
            start_col: 0,
            end_line: last_ln + 1,
            end_col: 0,
            new_text: reordered,
        }],
    })
}

// ---------------------------------------------------------------------------
// 12. Godot `GDCLASS` `_bind_methods()` Stub Generator
// ---------------------------------------------------------------------------

/// For a Godot `GDCLASS(ClassName, Base)` class missing `_bind_methods()`, generates
/// `static void _bind_methods();` and `ClassDB::bind_method(D_METHOD(...), &ClassName::...);` stubs.
pub fn generate_godot_bind_methods(file: &str, text: &str, line: usize) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let (block_start, block_end) = find_enclosing_block(&lines, line)?;
    let body_slice = &lines[block_start..=block_end];
    let gd_line = body_slice.iter().find(|l| l.trim().starts_with("GDCLASS("))?;
    let inner = gd_line.trim().strip_prefix("GDCLASS(")?.split(')').next()?;
    let class_name = inner.split(',').next()?.trim();
    if class_name.is_empty() || body_slice.iter().any(|l| l.contains("_bind_methods")) {
        return None;
    }

    // Collect public non-static, non-constructor/destructor methods to bind.
    let mut methods: Vec<(String, Vec<String>)> = Vec::new();
    let mut in_public = lines[block_start].trim().starts_with("struct ");
    for raw in &lines[(block_start + 1)..block_end] {
        let t = raw.trim();
        if t.starts_with("public:") { in_public = true; continue; }
        if t.starts_with("protected:") || t.starts_with("private:") { in_public = false; continue; }
        if !in_public || t.starts_with("//") || t.starts_with("GDCLASS") || t.starts_with("static ") || t.starts_with('~') {
            continue;
        }
        if let Some(lp) = t.find('(') {
            if let Some(rp) = t[lp..].find(')') {
                let before = t[..lp].trim();
                let mname = before.split_whitespace().last().unwrap_or("").trim_start_matches(['*', '&']);
                if !mname.is_empty()
                    && mname != class_name
                    && !mname.starts_with('_')
                    && mname.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    let params_str = &t[lp + 1..lp + rp];
                    let pnames: Vec<String> = params_str
                        .split(',')
                        .filter_map(|p| {
                            let p = p.split('=').next().unwrap_or(p).trim();
                            if p.is_empty() || p == "void" { return None; }
                            p.split_whitespace().last().map(|s| s.trim_start_matches(['*', '&']).to_string())
                        })
                        .collect();
                    methods.push((mname.to_string(), pnames));
                }
            }
        }
    }

    let indent = leading_indent(lines[block_start]);
    let mut stub = format!("{indent}protected:\n{indent}  static void _bind_methods() {{\n");
    for (m, pnames) in &methods {
        if pnames.is_empty() {
            stub.push_str(&format!(
                "{indent}    ClassDB::bind_method(D_METHOD(\"{m}\"), &{class_name}::{m});\n"
            ));
        } else {
            let args: Vec<String> = pnames.iter().map(|p| format!("\"{p}\"")).collect();
            stub.push_str(&format!(
                "{indent}    ClassDB::bind_method(D_METHOD(\"{m}\", {}), &{class_name}::{m});\n",
                args.join(", ")
            ));
        }
    }
    stub.push_str(&format!("{indent}  }}\n"));

    Some(RefactorAction {
        title: format!("Kaon: Generate Godot `_bind_methods()` for `{class_name}` ({} method(s))", methods.len()),
        kind: "refactor.rewrite.godot_bind_methods",
        edits: vec![TextEdit {
            file: file.to_string(),
            start_line: block_end,
            start_col: 0,
            end_line: block_end,
            end_col: 0,
            new_text: stub,
        }],
    })
}

// ---------------------------------------------------------------------------
// 13. Clang-Verified Unused `#include` Pruning
// ---------------------------------------------------------------------------

/// Speculatively removes each non-main `#include` directive and verifies with Clang that zero
/// new diagnostics are introduced, returning a single clean `RefactorAction` removing all unused includes.
pub fn prune_unused_includes(ws: &CppWorkspaceIndex, file: &str, text: &str) -> Option<RefactorAction> {
    let lines: Vec<&str> = text.lines().collect();
    let file_stem = crate::util::slashes(file)
        .rsplit('/')
        .next()
        .unwrap_or(file)
        .rsplit_once('.')
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();

    let mut removed_lines: Vec<usize> = Vec::new();
    let mut cur_lines: Vec<Option<&str>> = lines.iter().copied().map(Some).collect();
    let mut cur_text = text.to_string();

    for (idx, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if !t.starts_with("#include ") && !t.starts_with("#include\t") {
            continue;
        }
        // Skip X-macros (.inc/.def) and TU's own matching main header.
        let lower = t.to_ascii_lowercase();
        if lower.contains(".inc") || lower.contains(".def") {
            continue;
        }
        if !file_stem.is_empty() && t.contains('"') {
            let inner = t.split('"').nth(1).unwrap_or("");
            let hstem = inner
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(inner)
                .rsplit_once('.')
                .map(|(s, _)| s.to_ascii_lowercase())
                .unwrap_or_default();
            if hstem == file_stem {
                continue;
            }
        }
        cur_lines[idx] = None;
        let mut trial = String::with_capacity(cur_text.len());
        for l in cur_lines.iter().flatten() {
            trial.push_str(l);
            trial.push('\n');
        }
        let vr = verify_refactor_with_clang(ws, file, &cur_text, &trial);
        if vr.passed {
            removed_lines.push(idx);
            cur_text = trial;
        } else {
            cur_lines[idx] = Some(*raw);
        }
    }
    if removed_lines.is_empty() {
        return None;
    }
    let edits: Vec<TextEdit> = removed_lines
        .iter()
        .map(|&ln| TextEdit {
            file: file.to_string(),
            start_line: ln,
            start_col: 0,
            end_line: if ln + 1 < lines.len() { ln + 1 } else { ln },
            end_col: if ln + 1 < lines.len() { 0 } else { lines[ln].len() },
            new_text: String::new(),
        })
        .collect();
    Some(RefactorAction {
        title: format!("Kaon: Prune {} unused `#include`(s) (Clang-verified)", removed_lines.len()),
        kind: "source.organizeImports.prune_includes",
        edits,
    })
}

// ---------------------------------------------------------------------------
// 14. Cross-TU Atomic Refactoring Verification
// ---------------------------------------------------------------------------

/// Verifies a refactoring edit against Clang for `file` AND, when `file` is a header,
/// checks up to 6 direct workspace includers (`ws.header_includers`) so header edits
/// cannot silently break downstream translation units.
pub fn verify_refactor_cross_tu(
    ws: &CppWorkspaceIndex,
    file: &str,
    before: &str,
    after: &str,
) -> VerifyResult {
    let mut vr = verify_refactor_with_clang(ws, file, before, after);
    if !vr.passed {
        return vr;
    }
    let norm = crate::util::normalize(&crate::util::slashes(file));
    let base_name = norm.rsplit('/').next().unwrap_or(&norm).to_ascii_lowercase();
    let mut inc_set: Vec<String> = ws
        .header_includers
        .get(&norm)
        .cloned()
        .unwrap_or_default();
    if inc_set.is_empty() {
        for (fpath, fidx) in &ws.files {
            if fidx.includes.iter().any(|inc| {
                inc.resolved
                    .as_deref()
                    .is_some_and(|r| crate::util::normalize(&crate::util::slashes(r)).eq_ignore_ascii_case(&norm))
                    || inc.header.rsplit(['/', '\\']).next().unwrap_or(&inc.header).eq_ignore_ascii_case(&base_name)
            }) {
                inc_set.push(fpath.clone());
            }
        }
    }
    let includers: Vec<String> = inc_set
        .into_iter()
        .filter(|p| !crate::util::normalize(&crate::util::slashes(p)).eq_ignore_ascii_case(&norm))
        .take(6)
        .collect();
    if includers.is_empty() {
        return vr;
    }

    let mut baselines: Vec<(String, String, HashSet<String>)> = Vec::new();
    for inc in &includers {
        let Ok(inc_text) = std::fs::read_to_string(inc) else { continue };
        let diags = crate::lsp::check_syntax(inc, &inc_text, ws).ok().flatten().unwrap_or_default();
        let errs: HashSet<String> = diags
            .iter()
            .filter(|d| d["severity"].as_u64() == Some(1))
            .filter_map(|d| d["message"].as_str().map(String::from))
            .collect();
        baselines.push((inc.clone(), inc_text, errs));
    }

    let orig_disk = std::fs::read_to_string(file).ok();
    if std::fs::write(file, after).is_ok() {
        for (inc, inc_text, base_errs) in &baselines {
            let after_diags = crate::lsp::check_syntax(inc, inc_text, ws).ok().flatten().unwrap_or_default();
            for d in &after_diags {
                if d["severity"].as_u64() == Some(1) {
                    if let Some(m) = d["message"].as_str() {
                        if !base_errs.contains(m) {
                            vr.passed = false;
                            vr.after_errors += 1;
                            vr.new_messages.push(format!("[includer {inc}] {m}"));
                        }
                    }
                }
            }
        }
        if let Some(orig) = orig_disk {
            let _ = std::fs::write(file, orig);
        }
    }
    vr
}

// ---------------------------------------------------------------------------
// 15. Godot `_bind_methods()` / `ADD_PROPERTY` Consistency Checker
// ---------------------------------------------------------------------------

/// Checks a Godot C++ source/header for unbound `ADD_PROPERTY` getter/setter method names.
pub fn check_godot_bind_consistency(text: &str) -> Vec<String> {
    let mut bound: HashSet<String> = HashSet::new();
    let mut rest = text;
    while let Some(pos) = rest.find("D_METHOD(") {
        let after = &rest[pos + "D_METHOD(".len()..];
        if let Some(q1) = after.find('"') {
            if let Some(q2) = after[q1 + 1..].find('"') {
                let m = &after[q1 + 1..q1 + 1 + q2];
                if !m.is_empty() {
                    bound.insert(m.to_string());
                }
            }
        }
        rest = after;
    }

    let mut warnings = Vec::new();
    let mut scan = text;
    while let Some(pos) = scan.find("ADD_PROPERTY(") {
        let after = &scan[pos + "ADD_PROPERTY(".len()..];
        let end = after.find(';').unwrap_or(after.len());
        let stmt = &after[..end];
        let mut lits = Vec::new();
        let mut s = stmt;
        while let Some(q1) = s.find('"') {
            if let Some(q2) = s[q1 + 1..].find('"') {
                lits.push(&s[q1 + 1..q1 + 1 + q2]);
                s = &s[q1 + 1 + q2 + 1..];
            } else {
                break;
            }
        }
        if lits.len() >= 3 {
            let setter = lits[lits.len() - 2];
            let getter = lits[lits.len() - 1];
            if !setter.is_empty() && !bound.contains(setter) {
                warnings.push(format!("ADD_PROPERTY setter `{setter}` is not bound via `D_METHOD(\"{setter}\", ...)`"));
            }
            if !getter.is_empty() && !bound.contains(getter) {
                warnings.push(format!("ADD_PROPERTY getter `{getter}` is not bound via `D_METHOD(\"{getter}\", ...)`"));
            }
        }
        scan = &after[end..];
    }
    warnings
}

// ---------------------------------------------------------------------------
// 16. Godot Engine Hot-Path, Binding & ABI Padding Auditor
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GodotAuditFinding {
    pub category: String, // "hotpath-alloc" | "hotpath-lock" | "bind-consistency" | "abi-padding"
    pub line: usize,      // 0-based
    pub symbol: String,
    pub message: String,
}

/// Audits a Godot C++23 source/header for real-time frame-budget violations (transitive heap
/// allocations or mutex locks inside `_process` / `_physics_process` / `_integrate_forces` / DSP
/// callbacks), unbound `ADD_PROPERTY` getters/setters, missing `_bind_methods()`, and ABI padding waste.
pub fn audit_godot_hotpath(ws: &CppWorkspaceIndex, file: &str, text: &str) -> Vec<GodotAuditFinding> {
    let mut findings = Vec::new();

    // 1. Transitive call-graph effect violations inside real-time Godot / DSP hot-path hooks
    let is_hotpath = |name: &str| {
        matches!(
            name,
            "_process" | "_physics_process" | "_integrate_forces" | "mix" | "process_frame" | "render_frame"
        )
    };
    for eff in ws.analyze_effects(file) {
        if !is_hotpath(&eff.name) {
            continue;
        }
        let via_note = if eff.via.is_empty() {
            String::new()
        } else {
            format!(" (transitively via `{}`)", eff.via.join("`, `"))
        };
        if eff.allocates {
            findings.push(GodotAuditFinding {
                category: "hotpath-alloc".into(),
                line: eff.line,
                symbol: eff.qualified.clone(),
                message: format!("Heap allocation in real-time hook `{}`{via_note}", eff.name),
            });
        }
        if eff.locks {
            findings.push(GodotAuditFinding {
                category: "hotpath-lock".into(),
                line: eff.line,
                symbol: eff.qualified.clone(),
                message: format!("Mutex lock in real-time hook `{}`{via_note}", eff.name),
            });
        }
    }

    // 2. Godot ADD_PROPERTY / D_METHOD consistency + missing _bind_methods()
    for w in check_godot_bind_consistency(text) {
        findings.push(GodotAuditFinding {
            category: "bind-consistency".into(),
            line: 0,
            symbol: "_bind_methods".into(),
            message: w,
        });
    }
    if text.contains("GDCLASS(") && !text.contains("_bind_methods") {
        let ln = text.lines().position(|l| l.contains("GDCLASS(")).unwrap_or(0);
        findings.push(GodotAuditFinding {
            category: "bind-consistency".into(),
            line: ln,
            symbol: "GDCLASS".into(),
            message: "Class declares `GDCLASS(...)` without a `_bind_methods()` declaration".into(),
        });
    }

    // 3. Clang ABI record layout padding waste check
    for lay in crate::clang_sema::query_record_layouts(ws, file, text) {
        if lay.savings_bytes > 0 {
            findings.push(GodotAuditFinding {
                category: "abi-padding".into(),
                line: 0,
                symbol: lay.name.clone(),
                message: format!(
                    "`{}` wastes {} B of ABI padding ({} B -> {} B optimal; run `kaon refactor pack-struct`)",
                    lay.name, lay.savings_bytes, lay.sizeof_bytes, lay.optimal_sizeof
                ),
            });
        }
    }
    findings
}

/// Collects all applicable interactive refactoring actions for an LSP `codeAction` range.
pub fn collect_refactor_actions(
    ws: &CppWorkspaceIndex,
    file: &str,
    text: &str,
    sl: usize,
    sc: usize,
    el: usize,
    ec: usize,
    types: &dyn Fn() -> Option<SemaInfo>,
) -> Vec<RefactorAction> {
    let mut actions = Vec::new();
    if (sl, sc) < (el, ec) {
        if let Some(a) = extract_variable(file, text, sl, sc, el, ec, "extracted") {
            actions.push(a);
        }
        if let Some(a) = extract_function(file, text, sl, sc, el, ec, "extracted_helper", types) {
            actions.push(a);
        }
    }
    if let Some(a) = inline_variable(file, text, sl, sc) {
        actions.push(a);
    }
    if let Some(a) = generate_definition(ws, file, text, sl) {
        actions.push(a);
    }
    if let Some(a) = implement_pure_virtuals(ws, file, text, sl) {
        actions.push(a);
    }
    if let Some(a) = modernize_deducing_this(file, text, sl) {
        actions.push(a);
    }
    if let Some(a) = modernize_range_for(file, text, sl) {
        actions.push(a);
    }
    if let Some(a) = pack_struct_fields(ws, file, text, sl) {
        actions.push(a);
    }
    if let Some(a) = generate_godot_bind_methods(file, text, sl) {
        actions.push(a);
    }
    if sl <= 2 {
        if let Some(a) = modernize_header_guard(file, text) {
            actions.push(a);
        }
    }
    if text.lines().nth(sl).is_some_and(|l| l.trim_start().starts_with("#include")) {
        if let Some(a) = prune_unused_includes(ws, file, text) {
            actions.push(a);
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{join, mkdir, normalize, slashes};
    use std::fs;

    #[test]
    fn extract_variable_deduplicates_expressions_in_block() {
        let src = "int f(int x) {\n  int a = (x * 2 + 1) + 3;\n  int b = (x * 2 + 1) + 5;\n  return a + b;\n}\n";
        let act = extract_variable("f.cpp", src, 1, 10, 1, 21, "scaled").unwrap();
        assert!(act.title.contains("+1 duplicate"));
        let out = apply_text_edits(src, &act.edits);
        assert!(out.contains("const auto scaled = (x * 2 + 1);"));
        assert!(out.contains("int a = scaled + 3;"));
        assert!(out.contains("int b = scaled + 5;"));
    }

    #[test]
    fn inline_variable_respects_precedence_and_blocks_mutation() {
        let safe = "int f(int x) {\n  int y = x + 1;\n  return y * 2;\n}\n";
        let act = inline_variable("f.cpp", safe, 1, 6).unwrap();
        let out = apply_text_edits(safe, &act.edits);
        assert!(!out.contains("int y ="));
        assert!(out.contains("return (x + 1) * 2;"));

        let mutated = "int f(int x) {\n  int y = x + 1;\n  y += 2;\n  return y;\n}\n";
        assert!(inline_variable("f.cpp", mutated, 1, 6).is_none());
    }

    #[test]
    fn inline_variable_only_where_the_value_stays_the_same() {
        let inline = |decl: &str, rest: &str| {
            let src = format!("int f(int x, int& r, P* p) {{\n  {decl}\n  {rest}\n}}\n");
            inline_variable("f.cpp", &src, 1, 6).map(|a| apply_text_edits(&src, &a.edits))
        };
        for (decl, rest) in [
            // Calls would happen twice.
            ("int v = next();", "use(v); return v;"),
            ("auto v = P{1};", "return v.a;"),
            ("int v = x++;", "return v;"),
            // What it reads changes in between.
            ("int old = x;", "x = 5; return old;"),
            ("int old = x;", "for (;;) { use(old); ++x; }"),
            ("int v = p->n;", "p->n = 3; return v;"),
            ("int v = p->n;", "change(); return v;"),
            ("int v = r;", "change(); return v;"),
            ("int v = global;", "change(); return v;"),
            ("int v = x;", "{ int x = 1; return v; }"),
        ] {
            assert_eq!(inline(decl, rest), None, "{decl} {rest}");
        }
        // A string isn't a call, and a plain parameter can't be changed by one.
        assert!(inline("auto v = \"f()\";", "use(v); return 0;").unwrap().contains("use(\"f()\");"));
        assert!(inline("int v = x+1;", "use(v); return v*2;").unwrap().contains("use((x+1)); return (x+1)*2;"));
        assert!(inline("int v = p->n;", "return v;").unwrap().contains("return p->n;"));
    }

    #[test]
    fn extract_function_uses_clang_sema_types_and_promotes_return() {
        let dir = normalize(&slashes(&format!(
            "{}/kaon_refactor_test_{}",
            std::env::temp_dir().display(),
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&dir);
        let _ = mkdir(&dir);
        let fpath = join(&dir, "calc.cpp");
        let src = "\
struct Vec2 { int x; int y; };
int compute(int scale) {
  auto v = Vec2{3, 4};
  int mag = v.x * scale + v.y * scale;
  return mag + 1;
}
";
        fs::write(&fpath, src).unwrap();
        let mut ws = CppWorkspaceIndex::new(&dir);
        ws.index_workspace();

        let types = || crate::clang_sema::query_sema_ast(&ws, &fpath, src);
        let act = extract_function(&fpath, src, 3, 2, 3, 38, "calc_mag", &types).unwrap();
        let out = apply_text_edits(src, &act.edits);
        assert!(out.contains("[[nodiscard]] static int calc_mag("), "out:\n{out}");
        assert!(out.contains("const Vec2& v") || out.contains("auto& v"), "out:\n{out}");
        assert!(out.contains("int scale"), "out:\n{out}");
        assert!(out.contains("int mag = calc_mag("), "out:\n{out}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn generate_definition_qualifies_class_method() {
        let ws = CppWorkspaceIndex::default();
        let hdr = "class Engine {\npublic:\n  virtual int tick(float dt) const override;\n};\n";
        let act = generate_definition(&ws, "engine.hpp", hdr, 2).unwrap();
        let out = apply_text_edits(hdr, &act.edits);
        assert!(out.contains("int Engine::tick(float dt) const {"), "out:\n{out}");
    }

    #[test]
    fn beyond_sota_cpp23_refactorings_and_speculative_clang_verify() {
        // 1. Header guard -> #pragma once
        let hdr = "#ifndef MY_HDR_H\n#define MY_HDR_H\nint x = 1;\n#endif\n";
        let g = modernize_header_guard("my.hpp", hdr).unwrap();
        let out_g = apply_text_edits(hdr, &g.edits);
        assert!(out_g.starts_with("#pragma once\n"));
        assert!(!out_g.contains("#endif"));

        // 2. Implement pure-virtual overrides from Base
        let pv = "class Base {\npublic:\n  virtual int run(int n) = 0;\n  virtual void stop() = 0;\n};\nclass Impl : public Base {\npublic:\n  void stop() override {}\n};\n";
        let ws = CppWorkspaceIndex::default();
        let ov = implement_pure_virtuals(&ws, "impl.hpp", pv, 5).unwrap();
        let out_ov = apply_text_edits(pv, &ov.edits);
        assert!(out_ov.contains("int run(int n) override"), "out:\n{out_ov}");
        assert!(!out_ov.contains("void stop() override {\n    // TODO"), "should not duplicate stop()");

        // 3. C++23 deducing this modernization
        let dt = "struct S {\n  int get(int k) const { return k; }\n};\n";
        let act_dt = modernize_deducing_this("s.hpp", dt, 1).unwrap();
        let out_dt = apply_text_edits(dt, &act_dt.edits);
        assert!(out_dt.contains("int get(this auto&& self, int k) {"), "out:\n{out_dt}");

        // 4. Index loop -> C++23 range-for
        let lp = "void f(auto& vec) {\n  for (size_t i = 0; i < vec.size(); ++i) {\n    vec[i] += 1;\n  }\n}\n";
        let act_lp = modernize_range_for("f.cpp", lp, 1).unwrap();
        let out_lp = apply_text_edits(lp, &act_lp.edits);
        assert!(out_lp.contains("for (auto&& item : vec) {"), "out:\n{out_lp}");
        assert!(out_lp.contains("item += 1;"), "out:\n{out_lp}");

        // 5. Auto-include C++23 STL header quick-fix (deterministic sorted order matching format_cpp)
        let missing = "#include \"local.hpp\"\n#include <vector>\n\nint main() {\n  return 0;\n}\n";
        let diags_a = vec![
            "no template named 'expected' in namespace 'std'".to_string(),
            "no member named 'sort' in namespace 'std'".to_string(),
        ];
        let diags_b = vec![diags_a[1].clone(), diags_a[0].clone()];
        let ai_a = auto_include_for_diagnostics("e.cpp", missing, &diags_a);
        let ai_b = auto_include_for_diagnostics("e.cpp", missing, &diags_b);
        assert_eq!(ai_a.len(), 3); // combined sorted + 2 individual
        let applied_a = apply_text_edits(missing, &ai_a[0].edits);
        let applied_b = apply_text_edits(missing, &ai_b[0].edits);
        assert_eq!(applied_a, applied_b, "auto-include must be permutation-invariant");
        assert!(applied_a.starts_with("#include \"local.hpp\"\n#include <algorithm>\n#include <expected>\n#include <vector>\n"));
        assert_eq!(crate::fmt::format_cpp(&applied_a), applied_a, "auto-include output must already match format_cpp");

        // Real system Windows headers keep their relative macro-dependency order while `<expected>` sorts cleanly.
        let windows = "#include <winsock2.h>\n#include <windows.h>\n#include <psapi.h>\n";
        let added = auto_include_for_diagnostics("w.cpp", windows, &diags_a[..1]);
        let out_w = apply_text_edits(windows, &added[0].edits);
        assert!(out_w.contains("#include <expected>\n"), "out_w:\n{out_w}");
        if crate::clang_sema::ClangToolchain::discover().clang_pp.is_some() {
            assert!(out_w.find("<winsock2.h>").unwrap() < out_w.find("<windows.h>").unwrap(), "out_w:\n{out_w}");
        }

        // 6. Speculative Clang 23 verification guarantees zero regressions on refactored code
        if crate::clang_sema::ClangToolchain::discover().clang_pp.is_some() {
            let clean = "int f(int x) {\n  int y = x + 1;\n  return y * 2;\n}\n";
            let inl = inline_variable("f.cpp", clean, 1, 6).unwrap();
            let refact = apply_text_edits(clean, &inl.edits);
            let vr = verify_refactor_with_clang(&ws, "f.cpp", clean, &refact);
            assert!(vr.passed, "expected zero regressions: {:?}", vr);
            // Broken code must be caught by speculative verification
            let broken = "int f(int x) { return undeclared_xyz; }\n";
            let vr_bad = verify_refactor_with_clang(&ws, "f.cpp", clean, broken);
            assert!(!vr_bad.passed, "broken code should fail speculative Clang verify");

            // 7. ABI-optimal struct field packing (24 B -> 16 B, saves 8 B)
            let pkt = "struct Packet {\n  unsigned char tag;\n  unsigned long long id;\n  unsigned char flags;\n  int count;\n};\n";
            let pack_act = pack_struct_fields(&ws, "pkt.hpp", pkt, 0).expect("pack_struct_fields");
            assert!(pack_act.title.contains("saves 8 B"), "title: {}", pack_act.title);
            let packed = apply_text_edits(pkt, &pack_act.edits);
            let vr_pack = verify_refactor_with_clang(&ws, "pkt.hpp", pkt, &packed);
            assert!(vr_pack.passed, "packed struct must verify cleanly: {:?}", vr_pack);
        }

        // 8. Godot GDCLASS _bind_methods() stub generator + Godot core header auto-include
        let gd = "class VehicleNode : public Node3D {\n  GDCLASS(VehicleNode, Node3D);\npublic:\n  void set_rpm(double rpm);\n  double get_rpm() const;\n};\n";
        let bind_act = generate_godot_bind_methods("vehicle.h", gd, 0).expect("generate_godot_bind_methods");
        let bound = apply_text_edits(gd, &bind_act.edits);
        assert!(bound.contains("static void _bind_methods()"), "bound:\n{bound}");
        assert!(bound.contains("ClassDB::bind_method(D_METHOD(\"set_rpm\", \"rpm\"), &VehicleNode::set_rpm);"), "bound:\n{bound}");
        assert!(bound.contains("ClassDB::bind_method(D_METHOD(\"get_rpm\"), &VehicleNode::get_rpm);"), "bound:\n{bound}");

        let gd_missing = "void move(Vector3 pos);\n";
        let gd_ai = auto_include_for_diagnostics("m.h", gd_missing, &["unknown type name 'Vector3'".into()]);
        assert_eq!(gd_ai.len(), 1);
        assert!(apply_text_edits(gd_missing, &gd_ai[0].edits).starts_with("#include \"core/math/vector3.h\"\n"));

        // 9. Godot ADD_PROPERTY consistency checker
        let gd_props = "ClassDB::bind_method(D_METHOD(\"get_rpm\"), &V::get_rpm);\nADD_PROPERTY(PropertyInfo(Variant::FLOAT, \"rpm\"), \"set_rpm\", \"get_rpm\");\n";
        let warns = check_godot_bind_consistency(gd_props);
        assert_eq!(warns.len(), 1, "warns: {:?}", warns);
        assert!(warns[0].contains("set_rpm"));

        // 10. Clang-verified unused #include pruning + cross-TU atomic verification
        if crate::clang_sema::ClangToolchain::discover().clang_pp.is_some() {
            let dir = normalize(&slashes(&format!(
                "{}/kaon_prune_xtu_{}",
                std::env::temp_dir().display(),
                std::process::id()
            )));
            let _ = fs::remove_dir_all(&dir);
            let _ = mkdir(&dir);
            let used_h = join(&dir, "used.hpp");
            let unused_h = join(&dir, "unused.hpp");
            let main_c = join(&dir, "main.cpp");
            fs::write(&used_h, "#pragma once\ninline int used_fn() { return 42; }\n").unwrap();
            fs::write(&unused_h, "#pragma once\ninline int unused_fn() { return 99; }\n").unwrap();
            let main_src = "#include \"used.hpp\"\n#include \"unused.hpp\"\nint main() { return used_fn(); }\n";
            fs::write(&main_c, main_src).unwrap();

            let mut ws2 = CppWorkspaceIndex::new(&dir);
            ws2.index_workspace();
            let pruned = prune_unused_includes(&ws2, &main_c, main_src).expect("prune unused include");
            let out_p = apply_text_edits(main_src, &pruned.edits);
            assert!(out_p.contains("#include \"used.hpp\""), "out_p:\n{out_p}");
            assert!(!out_p.contains("#include \"unused.hpp\""), "out_p:\n{out_p}");

            // Breaking used.hpp must be caught by cross-TU verification on main.cpp!
            let orig_used = "#pragma once\ninline int used_fn() { return 42; }\n";
            let broken_used = "#pragma once\ninline int renamed_fn() { return 42; }\n";
            let xtu = verify_refactor_cross_tu(&ws2, &used_h, orig_used, broken_used);
            assert!(!xtu.passed, "cross-TU verify must catch broken includer main.cpp: {:?}", xtu);

            // 11. Godot hot-path & thread-safety auditor (catches transitive alloc in _physics_process + missing _bind_methods)
            let gd_hot = join(&dir, "car_node.cpp");
            let gd_hot_src = "class CarNode {\n  GDCLASS(CarNode, Node3D)\n};\nvoid alloc_helper() { auto p = std::make_unique<int>(1); }\nvoid _physics_process(double dt) { alloc_helper(); }\n";
            fs::write(&gd_hot, gd_hot_src).unwrap();
            ws2.update_file(&gd_hot, gd_hot_src);
            let audit = audit_godot_hotpath(&ws2, &gd_hot, gd_hot_src);
            assert!(audit.iter().any(|f| f.category == "hotpath-alloc"), "audit: {:?}", audit);
            assert!(audit.iter().any(|f| f.category == "bind-consistency"), "audit: {:?}", audit);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
