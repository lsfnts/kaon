//! Finds headers that could be used instead of those that were: a file that is added to a folder which is searched earlier
//! changes what `#include` means, and no list of the files that a compile read shows it.
//!
//! What counts is a new one, compared with those that were there when it was compiled. So the order of the folders doesn't
//! have to be known, and a needless compile is the worst that a wrong guess does. Not found are files that are added to the
//! compiler's own folders, and those that `__has_include` asked for in vain.

use crate::util::{WINDOWS, dirname, is_abs, join, normalize, slashes};
use std::collections::HashMap;

/// What is in folders, each listed once (auto-refreshed if the directory's mtime changes).
#[derive(Default)]
pub struct Folders {
    lists: HashMap<String, (Option<std::time::Duration>, HashMap<String, bool>)>,
    /// What was found for a header, by the folders that were searched: most sources of a target have the same ones.
    known: HashMap<Vec<(String, String)>, HashMap<String, Vec<String>>>,
}

fn dir_mtime(dir: &str) -> Option<std::time::Duration> {
    let p = if dir.is_empty() { "." } else { dir };
    std::fs::metadata(p).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()
}

fn key(name: &str) -> String {
    if WINDOWS { name.to_lowercase() } else { name.to_string() }
}

fn full(base: &str, p: &str) -> String {
    if is_abs(p) { normalize(p) } else { normalize(&join(base, p)) }
}

impl Folders {
    /// Whether a name is in the folder, and is a folder itself.
    fn find(&mut self, dir: &str, name: &str) -> Option<bool> {
        let cur_mtime = dir_mtime(dir);
        let fresh = match self.lists.get(dir) {
            Some((cached_mt, _)) => {
                if let (Some(c), Some(m)) = (*cached_mt, cur_mtime) {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    c == m && c + std::time::Duration::from_millis(20) <= now
                } else {
                    false
                }
            }
            None => false,
        };
        if !fresh {
            let entries = std::fs::read_dir(if dir.is_empty() { "." } else { dir }).into_iter().flatten().flatten();
            let is_dir = |e: &std::fs::DirEntry| match e.file_type() {
                Ok(t) if t.is_symlink() => e.path().is_dir(),
                t => t.is_ok_and(|t| t.is_dir()),
            };
            let list = entries.map(|e| (key(&e.file_name().to_string_lossy()), is_dir(&e))).collect();
            self.lists.insert(dir.to_string(), (cur_mtime, list));
            // Directory contents may have changed: invalidate derived candidate cache.
            self.known.clear();
        }
        self.lists[dir].1.get(&key(name)).copied()
    }

    /// Whether `dir` has the file `name`, which may have folders in it.
    pub fn has_file(&mut self, dir: &str, name: &str) -> bool {
        let first = name.split('/').next().unwrap_or(name);
        // Most folders don't even have the first part.
        if !matches!(first, "." | "..") {
            match self.find(dir, first) {
                None => return false,
                Some(is_dir) if first == name => return !is_dir,
                Some(_) => {}
            }
        }
        let there = normalize(&join(dir, name));
        self.find(dirname(&there), crate::util::basename(&there)) == Some(false)
    }

    /// The files that could be meant by the same `#include` as `p`, in folders by their full path and as written.
    fn instead_of(&mut self, base: &str, dirs: &[(String, String)], p: &str) -> Vec<String> {
        let own = key(&full(base, p));
        let mut found = Vec::new();
        // How it was written is one of the ends of the path.
        let starts = p.rmatch_indices('/').map(|(i, _)| i + 1).chain((!p.contains('/')).then_some(0)).take(5);
        for name in starts.map(|i| &p[i..]) {
            let first = name.split('/').next().unwrap_or(name);
            for (dir, written) in dirs {
                let Some(is_dir) = self.find(dir, first) else { continue };
                let there = join(dir, name);
                let is_file = if first == name {
                    !is_dir
                } else {
                    is_dir && self.find(dirname(&there), crate::util::basename(&there)) == Some(false)
                };
                if is_file && key(&there) != own {
                    found.push(normalize(&join(written, name)));
                }
            }
        }
        found
    }
}

/// The folders of a command that `#include` searches, as they are written.
pub fn include_dirs(argv: &[String]) -> Vec<String> {
    const OPTIONS: &[&str] = &["-isystem", "-iquote", "-idirafter", "-external:I", "/external:I", "-imsvc", "/imsvc", "-I", "/I"];
    let mut dirs: Vec<String> = Vec::new();
    let mut args = argv.iter();
    while let Some(a) = args.next() {
        // A path can start with /I too, but then it is only one more folder to look at.
        let Some(rest) = OPTIONS.iter().find_map(|o| a.strip_prefix(o)) else { continue };
        let dir = if rest.is_empty() { args.next().map(String::as_str).unwrap_or_default() } else { rest };
        let dir = normalize(&slashes(dir));
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The files that could be meant by the same `#include` as those that a compile read. `sources` weren't included.
pub fn candidates(
    folders: &mut Folders,
    base: &str,
    include_dirs: &[String],
    sources: &[String],
    read: &[String],
) -> Vec<String> {
    let is_header = |p: &&String| {
        let ext = crate::util::ext(p);
        !matches!(ext, "rs" | "pcm" | "pch" | "gch" | "rlib" | "rmeta") && !sources.contains(p)
    };
    // Quotes also search next to the file that has the `#include`. The folders of the system have absolute paths.
    let mut dirs: Vec<String> = include_dirs.to_vec();
    for p in read.iter().chain(sources).filter(|p| !is_abs(p) || include_dirs.iter().any(|d| is_abs(d) && p.starts_with(d.as_str()))) {
        let dir = dirname(p);
        if !dirs.iter().any(|d| d == dir) {
            dirs.push(dir.to_string());
        }
    }
    let dirs: Vec<(String, String)> = dirs.into_iter().map(|d| (full(base, &d), d)).collect();
    let mut known = folders.known.remove(&dirs).unwrap_or_default();
    let mut found = Vec::new();
    for p in read.iter().filter(is_header) {
        if !known.contains_key(p) {
            known.insert(p.clone(), folders.instead_of(base, &dirs, p));
        }
        found.extend(known[p].iter().cloned());
    }
    folders.known.insert(dirs, known);
    found.sort();
    found.dedup();
    found
}

/// Those that were surely there before `start`, in nanoseconds: the compile may not have seen others.
pub fn seen_by(base: &str, start: u64, found: Vec<String>) -> Vec<String> {
    let is_older = |p: &String| std::fs::metadata(full(base, p)).is_ok_and(|m| crate::exec::mtime_ns_of(&m) <= start);
    found.into_iter().filter(is_older).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn finds_what_could_be_meant_instead() {
        let argv = strings(&["cc", "-Ifirst", "-I", "second", "-isystem../sys", "-DI=x", "-c", "src/a.c"]);
        let dirs = include_dirs(&argv);
        assert_eq!(dirs, ["first", "second", "../sys"]);

        let base = std::env::temp_dir().join(format!("kaon-shadow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let write = |p: &str| {
            let p = base.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        };
        for p in ["second/lib/x.h", "second/y.h", "src/a.c", "second/a.c", "first/other.h"] {
            write(p);
        }
        let read = strings(&["src/a.c", "second/lib/x.h", "second/y.h", "/usr/include/stdio.h"]);
        let now = || {
            let base = slashes(&base.to_string_lossy());
            candidates(&mut Folders::default(), &base, &dirs, &strings(&["src/a.c"]), &read)
        };
        assert!(now().is_empty());
        write("first/lib/x.h");
        assert_eq!(now(), ["first/lib/x.h"]);
        // Next to the source, one with the name of a system header, and a folder, which isn't a header.
        write("src/y.h");
        write("first/stdio.h");
        std::fs::create_dir(base.join("first/y.h")).unwrap();
        assert_eq!(now(), ["first/lib/x.h", "first/stdio.h", "src/y.h"]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
