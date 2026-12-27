//! Finds headers that could be used instead of those that were: a file that is added to a folder which is searched earlier
//! changes what `#include` means, and no list of the files that a compile read shows it.
//!
//! What counts is a new one, compared with those that were there when it was compiled. So the order of the folders doesn't
//! have to be known, and a needless compile is the worst that a wrong guess does. Not found are files that are added to the
//! compiler's own folders, and those that `__has_include` asked for in vain.

use crate::util::{WINDOWS, dirname, is_abs, join, normalize, slashes};
use std::collections::{HashMap, HashSet};

/// What is in folders, each listed once. So one isn't for longer than what belongs together: files may be added after.
#[derive(Default)]
pub struct Folders {
    lists: HashMap<String, List>,
    /// Which of the listed folders have a name, and whether it is a folder there. Few have any one name.
    holders: HashMap<String, Vec<(usize, bool)>>,
    headers: HashMap<String, Header>,
}

struct Header {
    /// Its full path.
    own: String,
    /// How it may have been written: where each end of the path starts, and the first part of that.
    ends: Vec<(usize, String)>,
    /// Whether another file is meant by an end (by its index) in a folder (by its number).
    known: HashMap<(usize, usize), bool>,
}

struct List {
    number: usize,
    /// Whether a name is a folder.
    names: HashMap<String, bool>,
}

fn key(name: &str) -> String {
    if WINDOWS { name.to_lowercase() } else { name.to_string() }
}

fn full(base: &str, p: &str) -> String {
    if is_abs(p) { normalize(p) } else { normalize(&join(base, p)) }
}

impl Folders {
    /// The number of a folder.
    fn list(&mut self, dir: &str) -> usize {
        if !self.lists.contains_key(dir) {
            let entries = std::fs::read_dir(if dir.is_empty() { "." } else { dir }).into_iter().flatten().flatten();
            let is_dir = |e: &std::fs::DirEntry| match e.file_type() {
                Ok(t) if t.is_symlink() => e.path().is_dir(),
                t => t.is_ok_and(|t| t.is_dir()),
            };
            let names: HashMap<_, _> = entries.map(|e| (key(&e.file_name().to_string_lossy()), is_dir(&e))).collect();
            let number = self.lists.len();
            for (name, is_dir) in &names {
                self.holders.entry(name.clone()).or_default().push((number, *is_dir));
            }
            self.lists.insert(dir.to_string(), List { number, names });
        }
        self.lists[dir].number
    }

    /// Whether a name is in the folder, and is a folder itself.
    fn find(&mut self, dir: &str, name: &str) -> Option<bool> {
        self.list(dir);
        self.lists[dir].names.get(&key(name)).copied()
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

    /// The files that could be meant by the same `#include` as `p`. `dirs` has the full paths of folders by their number,
    /// and how each is written.
    fn instead_of(&mut self, base: &str, dirs: &[Option<(&str, Vec<&str>)>], p: &str, found: &mut Vec<String>) {
        let mut header = self.headers.remove(p).unwrap_or_else(|| {
            // How it was written is one of the ends of the path.
            let starts = p.rmatch_indices('/').map(|(i, _)| i + 1).chain((!is_abs(p)).then_some(0)).take(5);
            let ends = starts.map(|i| (i, key(p[i..].split('/').next().unwrap_or_default()))).collect();
            Header { own: key(&full(base, p)), ends, known: HashMap::new() }
        });
        let mut unknown = Vec::new();
        for (end, (start, first)) in header.ends.iter().enumerate() {
            let name = &p[*start..];
            for &(number, is_dir) in self.holders.get(first).into_iter().flatten() {
                let Some((dir, written)) = dirs.get(number).and_then(Option::as_ref) else { continue };
                match header.known.get(&(end, number)) {
                    Some(true) => found.extend(written.iter().map(|w| normalize(&join(w, name)))),
                    Some(false) => {}
                    None => unknown.push((end, number, is_dir, *dir, written, name)),
                }
            }
        }
        for (end, number, is_dir, dir, written, name) in unknown {
            let there = join(dir, name);
            let is_file = if name.contains('/') {
                is_dir && self.find(dirname(&there), crate::util::basename(&there)) == Some(false)
            } else {
                !is_dir
            };
            let other = is_file && key(&there) != header.own;
            header.known.insert((end, number), other);
            if other {
                found.extend(written.iter().map(|w| normalize(&join(w, name))));
            }
        }
        self.headers.insert(p.to_string(), header);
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
    let mut dirs: HashSet<&str> = include_dirs.iter().map(String::as_str).collect();
    let absolute: Vec<&String> = include_dirs.iter().filter(|d| is_abs(d)).collect();
    let is_searched = |p: &&String| !is_abs(p) || absolute.iter().any(|d| p.starts_with(d.as_str()));
    dirs.extend(read.iter().chain(sources).filter(is_searched).map(|p| dirname(p)));
    let dirs: Vec<(String, &str)> = dirs.into_iter().map(|d| (full(base, d), d)).collect();
    let mut by_number: Vec<Option<(&str, Vec<&str>)>> = Vec::new();
    for (dir, written) in &dirs {
        let n = folders.list(dir);
        if by_number.len() <= n {
            by_number.resize(n + 1, None);
        }
        by_number[n].get_or_insert_with(|| (dir, Vec::new())).1.push(written);
    }
    let mut found = Vec::new();
    for p in read.iter().filter(is_header) {
        folders.instead_of(base, &by_number, p, &mut found);
    }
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
