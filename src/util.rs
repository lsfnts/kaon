//! Paths, processes and files. All paths are strings with forward slashes.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};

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

/// The name of the build file in a folder: `kaon.build`, `meson.build`, or `CMakeLists.txt`.
pub fn build_file(dir: &str) -> Option<&'static str> {
    if is_file(&join(dir, "kaon.build")) {
        Some("kaon.build")
    } else if is_file(&join(dir, "meson.build")) {
        Some("meson.build")
    } else if is_file(&join(dir, "CMakeLists.txt")) {
        Some("CMakeLists.txt")
    } else {
        None
    }
}

/// The name of the options file in a folder: `kaon.options`, `meson.options`, or `meson_options.txt`.
pub fn options_file(dir: &str) -> Option<&'static str> {
    if is_file(&join(dir, "kaon.options")) {
        Some("kaon.options")
    } else if is_file(&join(dir, "meson.options")) {
        Some("meson.options")
    } else if is_file(&join(dir, "meson_options.txt")) {
        Some("meson_options.txt")
    } else {
        None
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    Other,
}

/// What is in a folder: by name, its entry kind, or `None` for a link, which only the system can follow. All of it is
/// `None` if the folder can't be listed.
type Listing = Option<HashMap<String, Option<EntryKind>>>;

/// Folders that have been listed. Asking the system for each file took most of the time of configuring.
static LISTINGS: LazyLock<Mutex<HashMap<String, Listing>>> = LazyLock::new(Default::default);

/// Has to be called after anything that may have created or deleted files in unknown folders.
pub fn forget_listings() {
    LISTINGS.lock().unwrap().clear();
}

/// Invalidates only one folder's cached listing (and its parent if it may have been created).
pub fn forget_dir(dir: &str) {
    let mut known = LISTINGS.lock().unwrap();
    known.remove(dir);
    let parent = dirname(dir);
    if !parent.is_empty() {
        known.remove(parent);
    }
}

fn list(dir: &str) -> Listing {
    // With the slash, as `C:` is not the root of that drive.
    let entries = match std::fs::read_dir(format!("{dir}/")) {
        Ok(e) => e,
        // There is nothing in a folder that doesn't exist.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(HashMap::new()),
        Err(_) => return None,
    };
    let entry = |e: std::io::Result<std::fs::DirEntry>| {
        let e = e.ok()?;
        let kind = e.file_type().ok()?;
        let name = e.file_name().to_string_lossy().into_owned();
        let entry_kind = if kind.is_symlink() {
            None
        } else if kind.is_file() {
            Some(EntryKind::File)
        } else if kind.is_dir() {
            Some(EntryKind::Dir)
        } else {
            Some(EntryKind::Other)
        };
        Some((if WINDOWS { name.to_ascii_lowercase() } else { name }, entry_kind))
    };
    entries.map(entry).collect()
}

/// Looks up `p` in the folder cache: `Some(Some(kind))` = cached entry kind,
/// `Some(None)` = definitely absent, `None` = fall back to the OS (symlink, root, or special name).
fn lookup_cached(p: &str) -> Option<Option<EntryKind>> {
    let p = p.trim_end_matches('/');
    let (dir, name) = match p.rsplit_once('/') {
        Some((d, n)) if !d.is_empty() && !matches!(n, "" | "." | "..") => (d, n),
        _ => return None,
    };
    // Names that Windows and macOS may know by another spelling than the one in the listing.
    if cfg!(target_os = "macos") || WINDOWS && (!name.is_ascii() || name.contains('~') || name.ends_with([' ', '.'])) {
        return None;
    }
    // Held while listing, so that `forget_listings()` can't come before an old listing is stored.
    let mut known = LISTINGS.lock().unwrap();
    if !known.contains_key(dir) {
        known.insert(dir.to_string(), list(dir));
    }
    let listing = known[dir].as_ref()?;
    match if WINDOWS { listing.get(&name.to_ascii_lowercase()) } else { listing.get(name) } {
        None => Some(None),
        Some(Some(entry_kind)) => Some(Some(*entry_kind)),
        Some(None) => None, // symlink: ask the OS
    }
}

/// Whether there is a file, or a link to one.
pub fn is_file(p: &str) -> bool {
    match lookup_cached(p) {
        Some(Some(EntryKind::File)) => true,
        Some(_) => false,
        None => Path::new(p).is_file(),
    }
}

/// Whether there is a directory, or a link to one.
pub fn is_dir(p: &str) -> bool {
    match lookup_cached(p) {
        Some(Some(EntryKind::Dir)) => true,
        Some(_) => false,
        None => Path::new(p).is_dir(),
    }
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
    std::fs::create_dir_all(p).map_err(|e| format!("can't create the folder {p}: {e}"))?;
    forget_dir(p);
    Ok(())
}

/// Writes a file unless it already has this content, so that its time stamp only changes with it.
pub fn write_if_changed(p: &str, content: &str) -> Result<bool, String> {
    if std::fs::read(p).is_ok_and(|old| old == content.as_bytes()) {
        return Ok(false);
    }
    let parent = dirname(p);
    if !parent.is_empty() {
        mkdir(parent)?;
    }
    let tmp = format!("{p}~");
    std::fs::write(&tmp, content).map_err(|e| format!("can't write {tmp}: {e}"))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("can't write {p}: {e}"))?;
    forget_dir(parent);
    Ok(true)
}

/// FIPS 180-4 SHA-1 hex digest, zero external dependencies.
pub fn sha1(s: &str) -> String {
    let msg = s.as_bytes();
    let bit_len = (msg.len() as u64) * 8;
    let mut padded = Vec::with_capacity((msg.len() + 9 + 63) & !63);
    padded.extend_from_slice(msg);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut w = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    format!("{:08x}{:08x}{:08x}{:08x}{:08x}", h[0], h[1], h[2], h[3], h[4])
}

/// The program that has all of LLVM's in it, if it's next to one of them. On Windows, that one may only be a launcher,
/// which is the same file in each version.
pub fn llvm_behind(program: &str) -> Option<String> {
    let llvm = join(dirname(program), if WINDOWS { "llvm.exe" } else { "llvm" });
    (!dirname(program).is_empty() && is_file(&llvm)).then_some(llvm)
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
pub fn is_executable(p: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub fn is_executable(_: &str) -> bool {
    true
}

/// Lets those run a file that can read it, or nobody.
#[cfg(unix)]
pub fn set_executable(p: &str, yes: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(p)?.permissions();
    let mode = permissions.mode();
    let new = if yes { mode | (mode & 0o444) >> 2 } else { mode & !0o111 };
    if new == mode {
        return Ok(());
    }
    permissions.set_mode(new);
    std::fs::set_permissions(p, permissions)
}

#[cfg(not(unix))]
pub fn set_executable(_: &str, _: bool) -> std::io::Result<()> {
    Ok(())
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
    let start = std::time::Instant::now();
    let r = run_inner(cmd, cwd, env, input);
    forget_listings();
    WAITED.fetch_add(start.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    r
}

/// Runs a read-only probe command (compiler/tool query) without invalidating directory listings.
pub fn run_readonly(cmd: &[String], cwd: &str, env: &[(String, String)], input: Option<&str>) -> Result<Output, String> {
    let start = std::time::Instant::now();
    let r = run_inner(cmd, cwd, env, input);
    WAITED.fetch_add(start.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    r
}

/// Microseconds that `run()` took, added up.
pub static WAITED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn run_inner(cmd: &[String], cwd: &str, env: &[(String, String)], input: Option<&str>) -> Result<Output, String> {
    use std::io::Write;
    if cmd.is_empty() {
        return Err("can't run empty command".into());
    }
    let mut c = Command::new(program_path(&cmd[0]));
    c.args(&cmd[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    c.envs(env.iter().map(|(k, v)| (k, v)));
    if !cwd.is_empty() {
        c.current_dir(cwd);
    }
    let mut child = c.spawn().map_err(|e| format!("can't run {}: {e}", cmd[0]))?;
    let o = if let Some(text) = input.filter(|t| !t.is_empty()) {
        let stdin = child.stdin.take();
        std::thread::scope(|s| {
            let writer = s.spawn(move || {
                if let Some(mut pipe) = stdin {
                    // The program may end without reading everything.
                    let _ = pipe.write_all(text.as_bytes());
                }
            });
            let out = child.wait_with_output();
            let _ = writer.join();
            out
        })
    } else {
        drop(child.stdin.take());
        child.wait_with_output()
    }
    .map_err(|e| format!("can't run {}: {e}", cmd[0]))?;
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
    fn files() {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-files-{}", std::process::id())).to_string_lossy());
        mkdir(&format!("{dir}/sub")).unwrap();
        write_if_changed(&format!("{dir}/Name.txt"), "").unwrap();
        for _ in 0..2 {
            assert!(is_file(&format!("{dir}/Name.txt")));
            assert_eq!(is_file(&format!("{dir}/name.TXT")), Path::new(&format!("{dir}/name.TXT")).is_file());
            assert!(!is_file(&format!("{dir}/sub")) && !is_file(&format!("{dir}/")) && !is_file(&format!("{dir}/..")));
            assert!(!is_file(&format!("{dir}/new")) && !is_file(&format!("{dir}/none/x")));
            assert!(is_file(&format!("{dir}/sub/../Name.txt")));
        }
        write_if_changed(&format!("{dir}/new"), "").unwrap();
        assert!(is_file(&format!("{dir}/new")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("new", format!("{dir}/link")).unwrap();
            std::os::unix::fs::symlink("gone", format!("{dir}/broken")).unwrap();
            forget_listings();
            assert!(is_file(&format!("{dir}/link")) && !is_file(&format!("{dir}/broken")));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn versions() {
        assert!(version_ok("1.13.1", ">=1.13.0"));
        assert!(version_ok("1.9", "<1.13"));
        assert!(version_ok("1.0", "==1.0"));
        assert!(!version_ok("23.1.7", "< 23"));
    }

    #[test]
    fn sha1_vectors() {
        assert_eq!(sha1(""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            sha1("abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"),
            "a49b2446a02c645bf419f995b67091253a04a259"
        );
    }
}
