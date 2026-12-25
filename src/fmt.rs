//! Zero-dependency canonical formatter for `kaon.build`, `meson.build`, `kaon.options`, and `meson.options`.

use crate::parse;
use crate::util::{absolute, is_dir, is_file, join, slashes, write_if_changed};
use crate::paint;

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

        // Dedent before closing block keywords or leading closing delimiters.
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

        // Track triple-quoted strings started on this line.
        if count_triple_quotes(trimmed) % 2 == 1 {
            in_multiline_str = true;
            continue;
        }

        // Update block indentation after opening keywords.
        if is_leading_keyword(trimmed, "if")
            || is_leading_keyword(trimmed, "elif")
            || is_leading_keyword(trimmed, "else")
            || is_leading_keyword(trimmed, "foreach")
        {
            block_indent += 1;
        }

        // Update bracket depth outside strings and comments.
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

/// Normalizes `key : value` -> `key: value` and comma spacing outside strings and comments.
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
            // Strip space before ':' if present, ensure single space after ':'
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

fn collect_build_files(dir: &str, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = slashes(&join(dir, &name));
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if !matches!(name.as_str(), ".git" | "build" | "target" | "node_modules") {
                collect_build_files(&path, out);
            }
        } else if matches!(name.as_str(), "kaon.build" | "meson.build" | "kaon.options" | "meson.options" | "meson_options.txt") {
            out.push(path);
        }
    }
}

/// `kaon fmt [--check] [FILE_OR_DIR...]`
pub fn fmt_cmd(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    let mut inputs = Vec::new();
    for a in args {
        match a.as_str() {
            "--check" => check = true,
            s if s.starts_with('-') => return Err(format!("fmt: unknown option {s}")),
            s => inputs.push(absolute(s)),
        }
    }
    if inputs.is_empty() {
        inputs.push(absolute("."));
    }

    let mut files = Vec::new();
    for inp in inputs {
        if is_dir(&inp) {
            collect_build_files(&inp, &mut files);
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
        let formatted = format_source(&orig).map_err(|e| format!("{f}: {e}"))?;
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
        println!("{} {} file(s) already formatted.", paint("OK:", 32), files.len());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_blocks_and_keywords_cleanly() {
        let messy = "\
project('demo','cpp',default_options:['cpp_std=c++23'])
if true
executable('app',
'main.cpp',
cpp_args:['-O2','-Wall']
)
else
message('off')
endif
";
        let got = format_source(messy).unwrap();
        let expected = "\
project('demo', 'cpp', default_options: ['cpp_std=c++23'])
if true
  executable('app',
    'main.cpp',
    cpp_args: ['-O2', '-Wall']
  )
else
  message('off')
endif
";
        assert_eq!(got, expected);
        // Formatting must be idempotent.
        assert_eq!(format_source(&got).unwrap(), got);
    }
}
