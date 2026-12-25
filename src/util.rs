//! Paths, processes and files. All paths are strings with forward slashes.

use std::path::Path;
use std::process::{Command, Stdio};

pub const WINDOWS: bool = cfg!(windows);

pub fn slashes(p: &str) -> String {
    if WINDOWS { p.replace('\\', "/") } else { p.to_string() }
}

pub fn is_abs(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/') || (WINDOWS && b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/')
}

/// Joins like Python's `os.path.join`: an absolute `b` replaces `a`.
pub fn join(a: &str, b: &str) -> String {
    if a.is_empty() || is_abs(b) {
        b.to_string()
    } else if b.is_empty() {
        a.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// Resolves `.` and `..` without looking at the disk. Empty for the current folder.
pub fn normalize(p: &str) -> String {
    let root_len = if p.starts_with('/') {
        1
    } else if is_abs(p) {
        3
    } else {
        0
    };
    let (root, rest) = p.split_at(root_len);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|l| *l != "..") => {
                parts.pop();
            }
            ".." if !root.is_empty() => {}
            _ => parts.push(part),
        }
    }
    format!("{root}{}", parts.join("/"))
}

/// `path` relative to `base`, both absolute. `None` if they are on different drives.
pub fn relative(path: &str, base: &str) -> Option<String> {
    let (path, base) = (normalize(path), normalize(base));
    let same = |a: &str, b: &str| if WINDOWS { a.eq_ignore_ascii_case(b) } else { a == b };
    let (p, b): (Vec<_>, Vec<_>) = (path.split('/').collect(), base.split('/').collect());
    if !same(p[0], b[0]) {
        return None;
    }
    let b_len = b.iter().rposition(|s| !s.is_empty()).map_or(0, |i| i + 1);
    let common = p.iter().zip(&b[..b_len]).take_while(|(x, y)| same(x, y)).count();
    let mut out = vec![".."; b_len - common];
    out.extend(p[common..].iter().filter(|s| !s.is_empty()));
    Some(if out.is_empty() { ".".into() } else { out.join("/") })
}

pub fn dirname(p: &str) -> &str {
    p.rfind('/').map_or("", |i| &p[..i])
}

pub fn basename(p: &str) -> &str {
    p.rfind('/').map_or(p, |i| &p[i + 1..])
}

/// The extension without its dot, or an empty string.
pub fn ext(p: &str) -> &str {
    let b = basename(p);
    b.rfind('.').filter(|i| *i > 0).map_or("", |i| &b[i + 1..])
}

pub fn stem(p: &str) -> &str {
    let b = basename(p);
    b.rfind('.').filter(|i| *i > 0).map_or(b, |i| &b[..i])
}

pub fn is_file(p: &str) -> bool {
    Path::new(p).is_file()
}

pub fn is_dir(p: &str) -> bool {
    Path::new(p).is_dir()
}

pub fn absolute(p: &str) -> String {
    let p = slashes(p);
    if is_abs(&p) {
        return normalize(&p);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    normalize(&join(&slashes(&cwd.to_string_lossy()), &p))
}

pub fn read(p: &str) -> Result<String, String> {
    std::fs::read_to_string(p).map_err(|e| format!("can't read {p}: {e}"))
}

pub fn mkdir(p: &str) -> Result<(), String> {
    std::fs::create_dir_all(p).map_err(|e| format!("can't create the folder {p}: {e}"))
}

/// Writes a file unless it already has this content, so that its time stamp only changes with it.
pub fn write_if_changed(p: &str, content: &str) -> Result<bool, String> {
    if std::fs::read(p).is_ok_and(|old| old == content.as_bytes()) {
        return Ok(false);
    }
    mkdir(dirname(p))?;
    let tmp = format!("{p}~");
    std::fs::write(&tmp, content).map_err(|e| format!("can't write {tmp}: {e}"))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("can't write {p}: {e}"))?;
    Ok(true)
}

pub fn sha1(s: &str) -> String {
    sha1_smol::Sha1::from(s).digest().to_string()
}

/// Finds a program in `PATH`, or checks one that has a folder in its name.
pub fn which(name: &str) -> Option<String> {
    let name = slashes(name);
    let exts: Vec<String> = if WINDOWS {
        let known = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).to_ascii_lowercase();
        let has_ext = known.split(';').any(|e| !e.is_empty() && name.to_ascii_lowercase().ends_with(e));
        let mut v: Vec<String> = known.split(';').filter(|e| !e.is_empty()).map(str::to_string).collect();
        if has_ext {
            v.insert(0, String::new());
        }
        v
    } else {
        vec![String::new()]
    };
    let try_dir = |dir: &str| {
        exts.iter().map(|e| format!("{}{e}", join(dir, &name))).find(|p| is_file(p) && is_executable(p))
    };
    if name.contains('/') {
        return try_dir("").map(|p| absolute(&p));
    }
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::split_paths(&path).find_map(|d| try_dir(&slashes(&d.to_string_lossy())))
}

#[cfg(unix)]
fn is_executable(p: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_: &str) -> bool {
    true
}

#[derive(Clone, Debug, Default)]
pub struct Output {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// The path to start a program with. On Windows it has backslashes: `cmd` takes `C:/Windows/...` for options.
pub fn program_path(name: &str) -> String {
    let p = which(name).unwrap_or_else(|| name.to_string());
    if WINDOWS { p.replace('/', "\\") } else { p }
}

/// Runs a command and collects what it prints, with `\n` line ends.
pub fn run(cmd: &[String], cwd: &str, env: &[(String, String)], input: Option<&str>) -> Result<Output, String> {
    use std::io::Write;
    let mut c = Command::new(program_path(&cmd[0]));
    c.args(&cmd[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    c.envs(env.iter().map(|(k, v)| (k, v)));
    if !cwd.is_empty() {
        c.current_dir(cwd);
    }
    let mut child = c.spawn().map_err(|e| format!("can't run {}: {e}", cmd[0]))?;
    if let Some(text) = input {
        // The program may end without reading everything.
        let _ = child.stdin.take().unwrap().write_all(text.as_bytes());
    }
    let o = child.wait_with_output().map_err(|e| format!("can't run {}: {e}", cmd[0]))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).replace("\r\n", "\n");
    Ok(Output { code: o.status.code().unwrap_or(-1), out: text(&o.stdout), err: text(&o.stderr) })
}

/// Compares versions as Meson does: number by number, and letters after numbers.
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn parts(s: &str) -> Vec<(bool, u64, &str)> {
        let mut out = Vec::new();
        let mut rest = s;
        while let Some(c) = rest.chars().next() {
            let kind = |c: char| if c.is_ascii_digit() { 0 } else { u8::from(c.is_ascii_alphabetic()) + 1 };
            let k = kind(c);
            let end = rest.find(|c| kind(c) != k).unwrap_or(rest.len());
            match k {
                0 => out.push((true, rest[..end].parse().unwrap_or(u64::MAX), "")),
                2 => out.push((false, 0, &rest[..end])),
                _ => {}
            }
            rest = &rest[end..];
        }
        out
    }
    parts(a).cmp(&parts(b))
}

/// Checks a condition such as `>=1.2`.
pub fn version_ok(version: &str, cond: &str) -> bool {
    let cond = cond.trim();
    let op_len = cond.find(|c| !"<>=!".contains(c)).unwrap_or(cond.len());
    let ord = version_cmp(version, cond[op_len..].trim());
    match &cond[..op_len] {
        ">=" => ord.is_ge(),
        "<=" => ord.is_le(),
        ">" => ord.is_gt(),
        "<" => ord.is_lt(),
        "!=" => ord.is_ne(),
        _ => ord.is_eq(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(normalize("a/./b/../../c"), "c");
        assert_eq!(normalize("../a/.."), "..");
        assert_eq!(normalize("/a/../.."), "/");
        assert_eq!(relative("/a/b/c", "/a/d").unwrap(), "../b/c");
        assert_eq!(relative("/a", "/a").unwrap(), ".");
        assert_eq!(relative("/a", "/a/build").unwrap(), "..");
        assert_eq!(relative("/a/b", "/").unwrap(), "a/b");
        assert_eq!((stem("x/a.b.c"), ext("x/a.b.c"), dirname("x/y/z"), basename("x")), ("a.b", "c", "x/y", "x"));
        if WINDOWS {
            assert_eq!(relative("C:/a", "D:/a"), None);
            assert_eq!(normalize("C:/a/../b"), "C:/b");
        }
    }

    #[test]
    fn versions() {
        assert!(version_ok("1.13.1", ">=1.13.0"));
        assert!(version_ok("1.9", "<1.13"));
        assert!(version_ok("1.0", "==1.0"));
        assert!(!version_ok("23.1.7", "< 23"));
    }
}
