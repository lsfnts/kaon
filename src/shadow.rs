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

/// Zero-allocation scanner extracting `#include` search directories directly from a shell command string.
/// Matches `split_argv` + `include_dirs` semantics without allocating tokens for non-include flags.
pub fn include_dirs_from_cmd(cmd: &str) -> Vec<String> {
    const OPTIONS: &[&str] = &["-isystem", "-iquote", "-idirafter", "-external:I", "/external:I", "-imsvc", "/imsvc", "-I", "/I"];
    let mut dirs: Vec<String> = Vec::new();
    let mut tok = String::new();
    let mut expect_dir = false;
    let bytes = cmd.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let push_dir = |dirs: &mut Vec<String>, raw: &str| {
        let dir = normalize(&slashes(raw));
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Fast skip for tokens that clearly cannot be include flags when not expecting a value.
        if !expect_dir && !matches!(bytes[i], b'-' | b'/' | b'"' | b'\'') {
            while i < len && !matches!(bytes[i], b' ' | b'\t') {
                if bytes[i] == b'"' {
                    i += 1;
                    while i < len && bytes[i] != b'"' {
                        if !WINDOWS && bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        i += 1;
                    }
                } else if !WINDOWS && bytes[i] == b'\'' {
                    i += 1;
                    while i < len && bytes[i] != b'\'' {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                } else if !WINDOWS && bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Parse one token into reusable `tok` buffer (zero alloc after warmup).
        tok.clear();
        let mut in_single = false;
        let mut in_double = false;
        while i < len {
            let b = bytes[i];
            if WINDOWS {
                match b {
                    b'"' => {
                        in_double = !in_double;
                        i += 1;
                    }
                    b' ' | b'\t' if !in_double => break,
                    _ => {
                        let ch = cmd[i..].chars().next().unwrap();
                        tok.push(ch);
                        i += ch.len_utf8();
                    }
                }
            } else {
                match b {
                    b'\\' if !in_single && i + 1 < len => {
                        let ch = cmd[i + 1..].chars().next().unwrap();
                        tok.push(ch);
                        i += 1 + ch.len_utf8();
                    }
                    b'\'' if !in_double => {
                        in_single = !in_single;
                        i += 1;
                    }
                    b'"' if !in_single => {
                        in_double = !in_double;
                        i += 1;
                    }
                    b' ' | b'\t' if !in_single && !in_double => break,
                    _ => {
                        let ch = cmd[i..].chars().next().unwrap();
                        tok.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
        }

        if expect_dir {
            push_dir(&mut dirs, &tok);
            expect_dir = false;
            continue;
        }
        if let Some(rest) = OPTIONS.iter().find_map(|o| tok.strip_prefix(o)) {
            if rest.is_empty() {
                expect_dir = true;
            } else {
                push_dir(&mut dirs, rest);
            }
        }
    }
    if expect_dir {
        push_dir(&mut dirs, "");
    }
    dirs
}

struct HeaderEnds<'a> {
    dir: &'a str,
    dir_num: u32,
    is_abs: bool,
    /// Precomputed `(dir_num, name_start)` pairs for files that actually exist on disk
    /// in another searched directory and could shadow this header. Empty for 99%+ of headers.
    hits: Vec<(u32, u32)>,
}

/// Immutable, parallel-built shadow-header index over a `KdepView` string table.
/// Pre-resolves all existing shadow candidates once per unique table entry in parallel,
/// turning per-edge `has_new_shadow` into an O(1) empty-slice check for 99%+ of headers.
pub struct ShadowIndex<'a> {
    table: &'a [&'a str],
    table_headers: Vec<Option<HeaderEnds<'a>>>,
    dir_to_num: HashMap<String, usize>,
    num_to_dir_len: usize,
}

fn read_dir_entries(dir: &str) -> HashMap<String, bool> {
    let entries = std::fs::read_dir(if dir.is_empty() { "." } else { dir }).into_iter().flatten().flatten();
    let is_dir = |e: &std::fs::DirEntry| match e.file_type() {
        Ok(t) if t.is_symlink() => e.path().is_dir(),
        t => t.is_ok_and(|t| t.is_dir()),
    };
    entries.map(|e| (key(&e.file_name().to_string_lossy()), is_dir(&e))).collect()
}

impl<'a> ShadowIndex<'a> {
    pub fn build(build_dir: &str, table: &'a [&'a str], extra_dirs: &[String]) -> Self {
        struct RawHdr<'a> {
            own: String,
            dir: &'a str,
            is_abs: bool,
            ends: Vec<(usize, String)>,
        }

        // 1. Precompute header metadata once per unique table entry in parallel.
        let raw_headers: Vec<Option<RawHdr<'a>>> = crate::cas::parallel_map_bounded(table, |&p| {
            let ext = crate::util::ext(p);
            if matches!(ext, "rs" | "pcm" | "pch" | "gch" | "rlib" | "rmeta") {
                return None;
            }
            let abs = is_abs(p);
            let starts = p.rmatch_indices('/').map(|(i, _)| i + 1).chain((!abs).then_some(0)).take(5);
            let ends = starts.map(|i| (i, key(p[i..].split('/').next().unwrap_or_default()))).collect();
            Some(RawHdr { own: key(&full(build_dir, p)), dir: dirname(p), is_abs: abs, ends })
        });

        // 2. Collect all unique searched directories once and read_dir them in parallel.
        let mut unique_dirs: HashSet<String> = HashSet::with_capacity(extra_dirs.len() + 256);
        for d in extra_dirs {
            unique_dirs.insert(full(build_dir, d));
        }
        let mut dir_cache: HashMap<&'a str, String> = HashMap::with_capacity(512);
        for hdr in raw_headers.iter().flatten() {
            let fd = dir_cache.entry(hdr.dir).or_insert_with(|| full(build_dir, hdr.dir));
            unique_dirs.insert(fd.clone());
        }
        let num_to_dir: Vec<String> = unique_dirs.into_iter().collect();
        let lists: Vec<HashMap<String, bool>> =
            crate::cas::parallel_map_bounded(&num_to_dir, |d| read_dir_entries(d));

        let mut dir_to_num: HashMap<String, usize> = HashMap::with_capacity(num_to_dir.len());
        let mut holders: HashMap<String, Vec<(usize, bool)>> = HashMap::with_capacity(num_to_dir.len() * 8);
        for (num, (dir, names)) in num_to_dir.iter().zip(lists.iter()).enumerate() {
            dir_to_num.insert(dir.clone(), num);
            for (name, &is_dir) in names {
                holders.entry(name.clone()).or_default().push((num, is_dir));
            }
        }

        // 3. Pre-resolve all real shadow hits once per unique table entry in parallel (11k vs 700k!).
        let extra_lists: std::sync::RwLock<HashMap<String, HashMap<String, bool>>> =
            std::sync::RwLock::new(HashMap::new());
        let find_in_dir = |dir: &str, name: &str| -> Option<bool> {
            let k = key(name);
            if let Some(&num) = dir_to_num.get(dir) {
                return lists[num].get(&k).copied();
            }
            if let Ok(guard) = extra_lists.read() {
                if let Some(m) = guard.get(dir) {
                    return m.get(&k).copied();
                }
            }
            let m = read_dir_entries(dir);
            let res = m.get(&k).copied();
            if let Ok(mut guard) = extra_lists.write() {
                guard.entry(dir.to_string()).or_insert(m);
            }
            res
        };

        let indices: Vec<usize> = (0..table.len()).collect();
        let table_headers: Vec<Option<HeaderEnds<'a>>> = crate::cas::parallel_map_bounded(&indices, |&idx| {
            let hdr = raw_headers[idx].as_ref()?;
            let p = table[idx];
            let dir_num = dir_cache
                .get(hdr.dir)
                .and_then(|fd| dir_to_num.get(fd))
                .map_or(u32::MAX, |&n| n as u32);
            let mut hits: Vec<(u32, u32)> = Vec::new();
            for (start, first) in &hdr.ends {
                let Some(hlist) = holders.get(first) else { continue };
                let name = &p[*start..];
                let has_slash = name.contains('/');
                for &(num, is_dir) in hlist {
                    let is_file = if has_slash {
                        if !is_dir {
                            false
                        } else {
                            let there = join(&num_to_dir[num], name);
                            find_in_dir(dirname(&there), crate::util::basename(&there)) == Some(false)
                        }
                    } else {
                        !is_dir
                    };
                    if is_file {
                        let there = join(&num_to_dir[num], name);
                        if key(&there) != hdr.own {
                            hits.push((num as u32, *start as u32));
                        }
                    }
                }
            }
            Some(HeaderEnds { dir: hdr.dir, dir_num, is_abs: hdr.is_abs, hits })
        });

        Self { table, table_headers, dir_to_num, num_to_dir_len: num_to_dir.len() }
    }

    /// Thread-safe, early-exit check for whether any new shadow header exists for an edge.
    pub fn has_new_shadow<'b>(
        &self,
        build_dir: &str,
        inc_dirs: &'b [String],
        sources: &'b [String],
        dep_ids: &[u32],
        shadow_ids: &[u32],
    ) -> bool
    where
        'a: 'b,
    {
        if inc_dirs.is_empty() {
            return false;
        }
        // Fast check: if no included header has any pre-resolved shadow hit anywhere, skip entirely!
        let mut any_hit = false;
        for &id in dep_ids {
            if let Some(hdr) = &self.table_headers[id as usize] {
                if !hdr.hits.is_empty() {
                    any_hit = true;
                    break;
                }
            }
        }
        if !any_hit {
            return false;
        }

        let abs_inc: Vec<&str> = inc_dirs.iter().filter(|d| is_abs(d)).map(String::as_str).collect();
        let mut dir_slot: Vec<u32> = vec![u32::MAX; self.num_to_dir_len];
        let mut written: Vec<Vec<&'b str>> = Vec::with_capacity(inc_dirs.len() + 16);

        let register_num = |num: usize, d: &'b str, dir_slot: &mut [u32], written: &mut Vec<Vec<&'b str>>| {
            let slot = dir_slot[num];
            if slot == u32::MAX {
                dir_slot[num] = written.len() as u32;
                written.push(vec![d]);
            } else {
                let list = &mut written[slot as usize];
                if !list.contains(&d) {
                    list.push(d);
                }
            }
        };

        for d in inc_dirs {
            let fd = full(build_dir, d);
            if let Some(&num) = self.dir_to_num.get(&fd) {
                register_num(num, d.as_str(), &mut dir_slot, &mut written);
            }
        }
        for s in sources {
            if !is_abs(s) || abs_inc.iter().any(|d| s.starts_with(d)) {
                let sd = dirname(s);
                let fd = full(build_dir, sd);
                if let Some(&num) = self.dir_to_num.get(&fd) {
                    register_num(num, sd, &mut dir_slot, &mut written);
                }
            }
        }
        for &id in dep_ids {
            if let Some(hdr) = &self.table_headers[id as usize] {
                if hdr.dir_num != u32::MAX {
                    let p = self.table[id as usize];
                    if !hdr.is_abs || abs_inc.iter().any(|d| p.starts_with(d)) {
                        register_num(hdr.dir_num as usize, hdr.dir, &mut dir_slot, &mut written);
                    }
                }
            }
        }

        for &id in dep_ids {
            let Some(hdr) = &self.table_headers[id as usize] else { continue };
            if hdr.hits.is_empty() {
                continue;
            }
            let p = self.table[id as usize];
            if sources.iter().any(|s| s == p) {
                continue;
            }
            for &(num, start) in &hdr.hits {
                let slot = dir_slot[num as usize];
                if slot == u32::MAX {
                    continue;
                }
                let name = &p[start as usize..];
                for &w in &written[slot as usize] {
                    let cand = normalize(&join(w, name));
                    if shadow_ids
                        .binary_search_by(|&sid| self.table[sid as usize].cmp(cand.as_str()))
                        .is_err()
                    {
                        return true;
                    }
                }
            }
        }
        false
    }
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

        // Verify zero-alloc `include_dirs_from_cmd` and parallel `ShadowIndex::has_new_shadow` parity.
        let cmd = "cc -Ifirst -I second -isystem../sys -DI=x -Wall -O2 -c src/a.c";
        assert_eq!(include_dirs_from_cmd(cmd), dirs);
        let base_s = slashes(&base.to_string_lossy());
        let table: Vec<&str> = vec![
            "src/a.c",
            "second/lib/x.h",
            "second/y.h",
            "/usr/include/stdio.h",
            "first/lib/x.h",
            "first/stdio.h",
            "src/y.h",
        ];
        let idx = ShadowIndex::build(&base_s, &table, &dirs);
        // Without shadow_ids recorded, new shadows must trigger `true`.
        assert!(idx.has_new_shadow(&base_s, &dirs, &strings(&["src/a.c"]), &[0, 1, 2, 3], &[]));
        // With all 3 shadows recorded (sorted by table string), no new shadow -> `false`.
        assert!(!idx.has_new_shadow(&base_s, &dirs, &strings(&["src/a.c"]), &[0, 1, 2, 3], &[4, 5, 6]));

        let _ = std::fs::remove_dir_all(&base);
    }
}
