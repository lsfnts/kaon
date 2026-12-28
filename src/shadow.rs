//! Finds headers that could be used instead of those that were: a file that is added to a folder which is searched earlier
//! changes what `#include` means, and no list of the files that a compile read shows it.
//!
//! What counts is a new one, compared with those that were there when it was compiled. So the order of the folders doesn't
//! have to be known, and a needless compile is the worst that a wrong guess does. Not found are files that are added to the
//! compiler's own folders, and those that `__has_include` asked for in vain.

use crate::util::{WINDOWS, dirname, is_abs, join, normalize, slashes};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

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
    names: Arc<HashMap<String, bool>>,
}

fn key(name: &str) -> String {
    if WINDOWS { name.to_lowercase() } else { name.to_string() }
}

fn full(base: &str, p: &str) -> String {
    if is_abs(p) { normalize(p) } else { normalize(&join(base, p)) }
}

fn scan_dir_entries(dir: &str) -> Arc<HashMap<String, bool>> {
    let entries = std::fs::read_dir(if dir.is_empty() { "." } else { dir }).into_iter().flatten().flatten();
    let is_dir = |e: &std::fs::DirEntry| match e.file_type() {
        Ok(t) if t.is_symlink() => e.path().is_dir(),
        t => t.is_ok_and(|t| t.is_dir()),
    };
    Arc::new(entries.map(|e| (key(&e.file_name().to_string_lossy()), is_dir(&e))).collect())
}

fn is_inside_dir(dir: &str, base: &str) -> bool {
    if base.is_empty() || dir.len() < base.len() {
        return false;
    }
    let head = &dir[..base.len()];
    let same = if WINDOWS { head.eq_ignore_ascii_case(base) } else { head == base };
    same && (dir.len() == base.len() || dir.as_bytes()[base.len()] == b'/')
}

impl Folders {
    /// The number of a folder.
    fn list(&mut self, dir: &str) -> usize {
        if !self.lists.contains_key(dir) {
            let names = scan_dir_entries(dir);
            let number = self.lists.len();
            for (name, is_dir) in names.iter() {
                self.holders.entry(name.clone()).or_default().push((number, *is_dir));
            }
            self.lists.insert(dir.to_string(), List { number, names });
        }
        self.lists[dir].number
    }

    /// Like `list`, but reuses `shared` for immutable directories outside `base` (the build dir).
    fn list_cached(
        &mut self,
        dir: &str,
        base: &str,
        shared: &RwLock<HashMap<String, Arc<HashMap<String, bool>>>>,
    ) -> usize {
        if !self.lists.contains_key(dir) {
            let in_build = is_inside_dir(dir, base);
            let names = if !in_build {
                if let Some(cached) = shared.read().unwrap().get(dir).cloned() {
                    cached
                } else {
                    let fresh = scan_dir_entries(dir);
                    shared.write().unwrap().insert(dir.to_string(), Arc::clone(&fresh));
                    fresh
                }
            } else {
                scan_dir_entries(dir)
            };
            let number = self.lists.len();
            for (name, is_dir) in names.iter() {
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

/// Like `candidates`, but shares directory listings across worker threads for directories outside `base`.
pub fn candidates_cached(
    base: &str,
    include_dirs: &[String],
    sources: &[String],
    read: &[String],
    shared: &RwLock<HashMap<String, Arc<HashMap<String, bool>>>>,
) -> Vec<String> {
    let mut folders = Folders::default();
    let is_header = |p: &&String| {
        let ext = crate::util::ext(p);
        !matches!(ext, "rs" | "pcm" | "pch" | "gch" | "rlib" | "rmeta") && !sources.contains(p)
    };
    let mut dirs: HashSet<&str> = include_dirs.iter().map(String::as_str).collect();
    let absolute: Vec<&String> = include_dirs.iter().filter(|d| is_abs(d)).collect();
    let is_searched = |p: &&String| !is_abs(p) || absolute.iter().any(|d| p.starts_with(d.as_str()));
    dirs.extend(read.iter().chain(sources).filter(is_searched).map(|p| dirname(p)));
    let dirs: Vec<(String, &str)> = dirs.into_iter().map(|d| (full(base, d), d)).collect();
    let mut by_number: Vec<Option<(&str, Vec<&str>)>> = Vec::new();
    for (dir, written) in &dirs {
        let n = folders.list_cached(dir, base, shared);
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

/// Extracts only `#include` search directories directly from a shell command line without
/// allocating `Vec<String>` for every compiler flag.
pub fn include_dirs_from_cmd(cmd: &str) -> Vec<String> {
    const OPTIONS: &[&str] = &["-isystem", "-iquote", "-idirafter", "-external:I", "/external:I", "-imsvc", "/imsvc", "-I", "/I"];
    let mut dirs: Vec<String> = Vec::new();
    let bytes = cmd.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut expect_dir = false;
    let mut tok = String::new();
    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        tok.clear();
        let mut in_single = false;
        let mut in_double = false;
        while i < n {
            let b = bytes[i];
            if !in_single && !in_double && b.is_ascii_whitespace() {
                break;
            }
            if b == b'\'' && !in_double {
                in_single = !in_single;
                i += 1;
                continue;
            }
            if b == b'"' && !in_single {
                in_double = !in_double;
                i += 1;
                continue;
            }
            if b == b'\\' && !in_single && !WINDOWS && i + 1 < n {
                i += 1;
                tok.push(bytes[i] as char);
                i += 1;
                continue;
            }
            let ch = cmd[i..].chars().next().unwrap();
            tok.push(ch);
            i += ch.len_utf8();
        }
        if expect_dir {
            expect_dir = false;
            let dir = normalize(&slashes(&tok));
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
            continue;
        }
        if let Some(rest) = OPTIONS.iter().find_map(|o| tok.strip_prefix(o)) {
            if rest.is_empty() {
                expect_dir = true;
            } else {
                let dir = normalize(&slashes(rest));
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

/// Parallel pre-resolved shadow header index keyed directly by `KdepView::table` dense `u32` IDs.
/// Shares directory listings already captured by `parallel_prestat_refs` so zero directories are
/// scanned twice, and pre-resolves each unique header once in parallel.
pub struct ShadowIndex {
    dir_to_id: HashMap<String, u32>,
    /// For each `table_id`: list of `(dir_id, suffix_start_byte)` where another file shadows `table[tid]`.
    header_hits: Vec<Vec<(u32, u16)>>,
}

impl ShadowIndex {
    pub fn build(
        base: &str,
        table: &[&str],
        used_headers: &[bool],
        all_dirs: &[String],
        pre_scanned: &HashMap<String, HashMap<String, bool>>,
    ) -> Self {
        // Assign dense IDs to all unique normalized full directory paths.
        let mut dir_to_id: HashMap<String, u32> = HashMap::with_capacity(all_dirs.len());
        let mut dir_paths: Vec<String> = Vec::with_capacity(all_dirs.len());
        let mut missing_dirs: Vec<(u32, String)> = Vec::new();
        for d in all_dirs {
            if dir_to_id.contains_key(d) {
                continue;
            }
            let id = dir_paths.len() as u32;
            dir_to_id.insert(d.clone(), id);
            dir_paths.push(d.clone());
            if !pre_scanned.contains_key(d) {
                missing_dirs.push((id, d.clone()));
            }
        }

        // Scan only directories not already captured during parallel_prestat_refs.
        let scanned_missing = crate::cas::parallel_map_bounded(&missing_dirs, |(id, dir)| {
            let entries = std::fs::read_dir(if dir.is_empty() { "." } else { dir.as_str() })
                .into_iter()
                .flatten()
                .flatten();
            let mut names: HashMap<String, bool> = HashMap::new();
            for e in entries {
                let is_dir = match e.file_type() {
                    Ok(t) if t.is_symlink() => e.path().is_dir(),
                    t => t.is_ok_and(|t| t.is_dir()),
                };
                names.insert(key(&e.file_name().to_string_lossy()), is_dir);
            }
            (*id, names)
        });

        let mut dir_entries: Vec<HashMap<String, bool>> = vec![HashMap::new(); dir_paths.len()];
        for (d, id) in &dir_to_id {
            if let Some(m) = pre_scanned.get(d) {
                dir_entries[*id as usize] = m.clone();
            }
        }
        for (id, m) in scanned_missing {
            dir_entries[id as usize] = m;
        }

        let mut holders: HashMap<String, Vec<(u32, bool)>> = HashMap::with_capacity(dir_paths.len() * 8);
        for (id, names) in dir_entries.iter().enumerate() {
            let uid = id as u32;
            for (name, &is_dir) in names {
                holders.entry(name.clone()).or_default().push((uid, is_dir));
            }
        }

        // Collect candidate header table IDs and resolve their shadow hits in parallel.
        let cand_ids: Vec<usize> = (0..table.len())
            .filter(|&tid| {
                used_headers.get(tid).copied().unwrap_or(false) && {
                    let ext = crate::util::ext(table[tid]);
                    !matches!(ext, "rs" | "pcm" | "pch" | "gch" | "rlib" | "rmeta")
                }
            })
            .collect();

        let resolved = crate::cas::parallel_map_bounded(&cand_ids, |&tid| {
            let p = table[tid];
            let own = key(&full(base, p));
            let mut hits: Vec<(u32, u16)> = Vec::new();
            let starts = p.rmatch_indices('/').map(|(i, _)| i + 1).chain((!is_abs(p)).then_some(0)).take(5);
            for start in starts {
                if start > u16::MAX as usize {
                    continue;
                }
                let name = &p[start..];
                let first = key(name.split('/').next().unwrap_or_default());
                let Some(hlist) = holders.get(&first) else { continue };
                let has_slash = name.contains('/');
                for &(dir_id, is_dir) in hlist {
                    let dir = &dir_paths[dir_id as usize];
                    let is_file = if has_slash {
                        if !is_dir {
                            false
                        } else {
                            let there = normalize(&join(dir, name));
                            let parent = dirname(&there);
                            if let Some(&pid) = dir_to_id.get(parent) {
                                dir_entries[pid as usize].get(&key(crate::util::basename(&there))) == Some(&false)
                            } else {
                                std::path::Path::new(&there).is_file()
                            }
                        }
                    } else {
                        !is_dir
                    };
                    if is_file && key(&normalize(&join(dir, name))) != own {
                        hits.push((dir_id, start as u16));
                    }
                }
            }
            (tid, hits)
        });

        let mut header_hits: Vec<Vec<(u32, u16)>> = vec![Vec::new(); table.len()];
        for (tid, hits) in resolved {
            header_hits[tid] = hits;
        }
        Self { dir_to_id, header_hits }
    }

    #[inline]
    pub fn dir_id(&self, full_dir: &str) -> Option<u32> {
        self.dir_to_id.get(full_dir).copied()
    }

    /// Returns `true` if any header in `dep_ids` has a shadow file in `edge_dirs` that is not in `shadow_ids`.
    pub fn has_new_shadow(
        &self,
        table: &[&str],
        dep_ids: &[u32],
        shadow_ids: &[u32],
        inputs: &[String],
        edge_dirs: &[(u32, &str)],
    ) -> bool {
        if edge_dirs.is_empty() {
            return false;
        }
        for &tid in dep_ids {
            let hits = &self.header_hits[tid as usize];
            if hits.is_empty() {
                continue;
            }
            let p = table[tid as usize];
            if inputs.iter().any(|s| s == p) {
                continue;
            }
            for &(dir_id, start) in hits {
                let name = &p[start as usize..];
                for &(ed_id, written) in edge_dirs {
                    if ed_id == dir_id {
                        let cand = normalize(&join(written, name));
                        if shadow_ids.binary_search_by(|&id| table[id as usize].cmp(cand.as_str())).is_err() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// Helper to normalize a directory relative to `base` (exposed for `exec.rs` ShadowIndex setup).
pub fn full_dir(base: &str, p: &str) -> String {
    full(base, p)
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
        assert_eq!(
            include_dirs_from_cmd("cc -Ifirst -I second -isystem../sys -DI=x -c src/a.c"),
            ["first", "second", "../sys"]
        );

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

        // Verify ShadowIndex matches `candidates` identically
        let base_s = slashes(&base.to_string_lossy());
        let table: Vec<&str> = vec!["src/a.c", "second/lib/x.h", "second/y.h", "/usr/include/stdio.h", "first/lib/x.h", "first/stdio.h", "src/y.h"];
        let used = vec![true, true, true, true, false, false, false];
        let all_dirs: Vec<String> = ["first", "second", "../sys", "src", "second/lib"].iter().map(|d| full_dir(&base_s, d)).collect();
        let idx = ShadowIndex::build(&base_s, &table, &used, &all_dirs, &HashMap::new());
        let edge_dirs: Vec<(u32, &str)> = ["first", "second", "../sys", "src", "second/lib"]
            .iter()
            .filter_map(|&w| idx.dir_id(&full_dir(&base_s, w)).map(|id| (id, w)))
            .collect();
        // With all 3 shadows known (ids 4, 5, 6), has_new_shadow is false; missing one -> true.
        assert!(!idx.has_new_shadow(&table, &[0, 1, 2, 3], &[4, 5, 6], &strings(&["src/a.c"]), &edge_dirs));
        assert!(idx.has_new_shadow(&table, &[0, 1, 2, 3], &[4, 5], &strings(&["src/a.c"]), &edge_dirs));
        let _ = std::fs::remove_dir_all(&base);
    }
}
