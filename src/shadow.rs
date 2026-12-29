//! Finds headers that could be used instead of those that were: a file that is added to a folder which is searched earlier
//! changes what `#include` means, and no list of the files that a compile read shows it.
//!
//! What counts is a new one, compared with those that were there when it was compiled. So the order of the folders doesn't
//! have to be known, and a needless compile is the worst that a wrong guess does. Not found are files that are added to the
//! compiler's own folders, and those that `__has_include` asked for in vain.

use crate::exec::{FxBuildHasher, FxHashMap, FxHashSet};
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
        // Fast skip for tokens that clearly cannot be include flags when not expecting a value:
        // include flags can only start with `-I`, `-i`, `-e`, `/I`, `/i`, `/e`, or a quote (`"`, `'`).
        let maybe_inc = expect_dir
            || match bytes[i] {
                b'"' | b'\'' => true,
                b'-' | b'/' => i + 1 < len && matches!(bytes[i + 1], b'I' | b'i' | b'e'),
                _ => false,
            };
        if !maybe_inc {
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

/// Directory entry metadata shared between `parallel_prestat_refs` and `ShadowIndex::build`.
/// `mtime_ns` is `None` for symlinks/reparse points so `prestat` resolves the link target accurately.
#[derive(Clone, Copy, Debug)]
pub struct DirEntryInfo {
    pub is_dir: bool,
    pub mtime_ns: Option<u64>,
}

pub type DirListing = FxHashMap<String, DirEntryInfo>;
pub type DirSnapshot = FxHashMap<String, DirListing>;

fn scan_dir_std(dir: &str) -> Option<DirListing> {
    let rd = std::fs::read_dir(if dir.is_empty() { "." } else { dir }).ok()?;
    let mut out = FxHashMap::with_capacity_and_hasher(32, FxBuildHasher);
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let k = if WINDOWS { name.to_lowercase() } else { name };
        let ft = e.file_type().ok();
        let is_link = ft.as_ref().is_none_or(|t| t.is_symlink());
        let (is_dir, mtime_ns) = if is_link {
            (e.path().is_dir(), None)
        } else {
            let is_dir = ft.is_some_and(|t| t.is_dir());
            let mt = e.metadata().ok().map(|m| crate::exec::mtime_ns_of(&m));
            (is_dir, mt)
        };
        out.insert(k, DirEntryInfo { is_dir, mtime_ns });
    }
    Some(out)
}

#[cfg(windows)]
mod win_dir {
    use super::{DirEntryInfo, DirListing, scan_dir_std};
    use crate::exec::{FxBuildHasher, FxHashMap};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    const INVALID_HANDLE_VALUE: isize = -1;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FIND_EX_INFO_BASIC: u32 = 1;
    const FIND_EX_SEARCH_NAME_MATCH: u32 = 0;
    const FIND_FIRST_EX_LARGE_FETCH: u32 = 2;
    const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct Win32FindDataW {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        n_file_size_high: u32,
        n_file_size_low: u32,
        dw_reserved0: u32,
        dw_reserved1: u32,
        c_file_name: [u16; 260],
        c_alternate_file_name: [u16; 14],
    }

    unsafe extern "system" {
        fn FindFirstFileExW(
            lp_file_name: *const u16,
            f_info_level_id: u32,
            lp_find_file_data: *mut Win32FindDataW,
            f_search_op: u32,
            lp_search_filter: *const std::ffi::c_void,
            dw_additional_flags: u32,
        ) -> isize;
        fn FindNextFileW(h_find_file: isize, lp_find_file_data: *mut Win32FindDataW) -> i32;
        fn FindClose(h_find_file: isize) -> i32;
    }

    #[inline]
    fn filetime_to_unix_ns(ft: FileTime) -> u64 {
        let ticks = ((ft.dw_high_date_time as u64) << 32) | (ft.dw_low_date_time as u64);
        ticks.saturating_sub(WINDOWS_TO_UNIX_EPOCH_100NS).saturating_mul(100)
    }

    #[inline]
    fn utf16_to_lower_key(units: &[u16]) -> String {
        if units.iter().all(|&u| u < 0x80) {
            let mut s = String::with_capacity(units.len());
            for &u in units {
                s.push((u as u8 as char).to_ascii_lowercase());
            }
            s
        } else {
            String::from_utf16_lossy(units).to_lowercase()
        }
    }

    /// Single-syscall-per-directory NTFS enumeration using `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`.
    /// Skips 8.3 short-name generation, uses 64 KiB kernel buffers, and returns both `is_dir` and exact `mtime_ns`.
    pub fn scan_dir_win(dir: &str) -> Option<DirListing> {
        let base = if dir.is_empty() { "." } else { dir };
        if base.len() >= 240 {
            return scan_dir_std(dir);
        }
        let mut pattern = String::with_capacity(base.len() + 3);
        for b in base.bytes() {
            pattern.push(if b == b'/' { '\\' } else { b as char });
        }
        if !pattern.ends_with('\\') {
            pattern.push('\\');
        }
        pattern.push('*');

        let wide: Vec<u16> = OsStr::new(&pattern).encode_wide().chain(std::iter::once(0)).collect();
        let mut data = std::mem::MaybeUninit::<Win32FindDataW>::uninit();
        let handle = unsafe {
            FindFirstFileExW(
                wide.as_ptr(),
                FIND_EX_INFO_BASIC,
                data.as_mut_ptr(),
                FIND_EX_SEARCH_NAME_MATCH,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut out = FxHashMap::with_capacity_and_hasher(32, FxBuildHasher);
        loop {
            let d = unsafe { data.assume_init_ref() };
            let nlen = d.c_file_name.iter().position(|&c| c == 0).unwrap_or(d.c_file_name.len());
            let name_u16 = &d.c_file_name[..nlen];
            let is_dot = (nlen == 1 && name_u16[0] == b'.' as u16)
                || (nlen == 2 && name_u16[0] == b'.' as u16 && name_u16[1] == b'.' as u16);
            if !is_dot && nlen > 0 {
                let k = utf16_to_lower_key(name_u16);
                let attrs = d.dw_file_attributes;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
                let info = if is_reparse {
                    let is_dir = Path::new(base).join(String::from_utf16_lossy(name_u16)).is_dir();
                    DirEntryInfo { is_dir, mtime_ns: None }
                } else {
                    DirEntryInfo {
                        is_dir: (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
                        mtime_ns: Some(filetime_to_unix_ns(d.ft_last_write_time)),
                    }
                };
                out.insert(k, info);
            }
            let ok = unsafe { FindNextFileW(handle, data.as_mut_ptr()) };
            if ok == 0 {
                break;
            }
        }
        unsafe { FindClose(handle) };
        Some(out)
    }
}

/// Fast OS-native directory enumeration returning lowercase-keyed `(is_dir, mtime_ns)` on Windows
/// (`FindFirstFileExW` + `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) and `read_dir` on POSIX.
pub fn scan_dir_fast(dir: &str) -> Option<DirListing> {
    #[cfg(windows)]
    {
        win_dir::scan_dir_win(dir)
    }
    #[cfg(not(windows))]
    {
        scan_dir_std(dir)
    }
}

struct HeaderEnds<'a> {
    dir: &'a str,
    dir_num: u32,
    is_abs: bool,
    /// Precomputed `(dir_num, name_start)` pairs for files that actually exist on disk
    /// in another searched directory and could shadow this header. Empty for 99%+ of headers.
    hits: Vec<(u32, u32)>,
}

/// Reusable per-worker scratch buffers for zero-allocation `ShadowIndex::has_new_shadow_with_scratch`.
pub struct ShadowScratch<'b> {
    dir_gen: Vec<u32>,
    dir_slot: Vec<u32>,
    epoch: u32,
    written_first: Vec<&'b str>,
    written_extra: Vec<(u32, &'b str)>,
    abs_inc: Vec<&'b str>,
}

impl<'b> ShadowScratch<'b> {
    pub fn new(num_dirs: usize) -> Self {
        Self {
            dir_gen: vec![0; num_dirs],
            dir_slot: vec![0; num_dirs],
            epoch: 0,
            written_first: Vec::with_capacity(64),
            written_extra: Vec::new(),
            abs_inc: Vec::with_capacity(8),
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.dir_gen.fill(0);
            self.epoch = 1;
        }
        self.written_first.clear();
        self.written_extra.clear();
        self.abs_inc.clear();
    }

    #[inline]
    fn register(&mut self, num: usize, d: &'b str) {
        if self.dir_gen[num] != self.epoch {
            self.dir_gen[num] = self.epoch;
            self.dir_slot[num] = self.written_first.len() as u32;
            self.written_first.push(d);
        } else {
            let slot = self.dir_slot[num];
            if self.written_first[slot as usize] != d
                && !self.written_extra.iter().any(|&(s, w)| s == slot && w == d)
            {
                self.written_extra.push((slot, d));
            }
        }
    }
}

/// Immutable, parallel-built shadow-header index over a `KdepView` string table.
/// Reuses `pre_scanned` directory snapshots from `parallel_prestat_refs`, prunes unsearched
/// system/SDK directories, and pre-resolves all real on-disk shadow hits once per unique table entry.
pub struct ShadowIndex<'a> {
    table: &'a [&'a str],
    table_headers: Vec<Option<HeaderEnds<'a>>>,
    dir_to_num: FxHashMap<String, u32>,
    written_to_num: FxHashMap<String, u32>,
    num_to_dir_len: usize,
}

impl<'a> ShadowIndex<'a> {
    pub fn num_dirs(&self) -> usize {
        self.num_to_dir_len
    }

    #[allow(dead_code)]
    pub fn build(
        build_dir: &str,
        table: &'a [&'a str],
        extra_dirs: &[String],
        pre_scanned: &DirSnapshot,
    ) -> Self {
        Self::build_active(build_dir, table, extra_dirs, pre_scanned, None)
    }

    pub fn build_active(
        build_dir: &str,
        table: &'a [&'a str],
        extra_dirs: &[String],
        pre_scanned: &DirSnapshot,
        active: Option<&[bool]>,
    ) -> Self {
        struct RawHdr<'a> {
            dir: &'a str,
            is_abs: bool,
            searched: bool,
            ends: [(u32, u32); 5],
            ends_len: u8,
        }

        let prof = std::env::var_os("KAON_PROFILE_STARTUP").is_some();
        let tb0 = std::time::Instant::now();
        let all_abs_inc: Vec<&str> = extra_dirs.iter().filter(|d| is_abs(d)).map(String::as_str).collect();

        // 1. Precompute stack-inline header metadata once per active table entry (zero heap allocs).
        let n_table = table.len();
        let indices: Vec<usize> = (0..n_table).collect();
        let raw_headers: Vec<Option<RawHdr<'a>>> = crate::cas::parallel_map_bounded(&indices, |&idx| {
            if active.is_some_and(|a| !a[idx]) {
                return None;
            }
            let p = table[idx];
            let ext = crate::util::ext(p);
            if matches!(ext, "rs" | "pcm" | "pch" | "gch" | "rlib" | "rmeta") {
                return None;
            }
            let abs = is_abs(p);
            let searched = !abs || all_abs_inc.iter().any(|d| p.starts_with(d));
            let mut ends = [(0u32, 0u32); 5];
            let mut ends_len = 0u8;
            for i in p.rmatch_indices('/').map(|(i, _)| i + 1).chain((!abs).then_some(0)).take(5) {
                let fe = p[i..].find('/').map_or(p.len(), |s| i + s);
                ends[ends_len as usize] = (i as u32, fe as u32);
                ends_len += 1;
            }
            Some(RawHdr { dir: dirname(p), is_abs: abs, searched, ends, ends_len })
        });
        let tb1 = std::time::Instant::now();

        // 2. Collect ONLY searched directories (pruning unsearched system/SDK dirs) and reuse `pre_scanned`.
        let mut unique_dirs: FxHashSet<String> = FxHashSet::with_capacity_and_hasher(extra_dirs.len() + 256, FxBuildHasher);
        let mut extra_fulls: Vec<String> = Vec::with_capacity(extra_dirs.len());
        for d in extra_dirs {
            let fd = full(build_dir, d);
            unique_dirs.insert(fd.clone());
            extra_fulls.push(fd);
        }
        let mut dir_cache: FxHashMap<&'a str, String> = FxHashMap::with_capacity_and_hasher(512, FxBuildHasher);
        for hdr in raw_headers.iter().flatten() {
            if hdr.searched {
                let fd = dir_cache.entry(hdr.dir).or_insert_with(|| full(build_dir, hdr.dir));
                unique_dirs.insert(fd.clone());
            }
        }
        let num_to_dir: Vec<String> = unique_dirs.into_iter().collect();

        // Only hit the OS for directories not already scanned during `parallel_prestat_refs`.
        let missing_indices: Vec<usize> = (0..num_to_dir.len())
            .filter(|&i| !pre_scanned.contains_key(&num_to_dir[i]))
            .collect();
        let tb2 = std::time::Instant::now();
        let scanned_missing: Vec<DirListing> = crate::cas::parallel_map_bounded(&missing_indices, |&i| {
            scan_dir_fast(&num_to_dir[i]).unwrap_or_else(|| FxHashMap::with_capacity_and_hasher(0, FxBuildHasher))
        });
        let tb3 = std::time::Instant::now();
        let mut missing_pos: Vec<usize> = vec![usize::MAX; num_to_dir.len()];
        for (pos, &idx) in missing_indices.iter().enumerate() {
            missing_pos[idx] = pos;
        }
        let empty_listing: DirListing = FxHashMap::with_capacity_and_hasher(0, FxBuildHasher);
        let get_listing = |num: usize| -> &DirListing {
            if let Some(m) = pre_scanned.get(&num_to_dir[num]) {
                m
            } else {
                let pos = missing_pos[num];
                if pos != usize::MAX { &scanned_missing[pos] } else { &empty_listing }
            }
        };

        let mut dir_to_num: FxHashMap<String, u32> = FxHashMap::with_capacity_and_hasher(num_to_dir.len(), FxBuildHasher);
        let mut holders: FxHashMap<&str, Vec<(u32, bool)>> =
            FxHashMap::with_capacity_and_hasher(num_to_dir.len() * 8, FxBuildHasher);
        for (num, dir) in num_to_dir.iter().enumerate() {
            dir_to_num.insert(dir.clone(), num as u32);
            for (name, info) in get_listing(num) {
                holders.entry(name.as_str()).or_default().push((num as u32, info.is_dir));
            }
        }
        let mut written_to_num: FxHashMap<String, u32> =
            FxHashMap::with_capacity_and_hasher(extra_dirs.len(), FxBuildHasher);
        for (d, fd) in extra_dirs.iter().zip(extra_fulls.iter()) {
            if let Some(&num) = dir_to_num.get(fd) {
                written_to_num.insert(d.clone(), num);
            }
        }
        let tb4 = std::time::Instant::now();

        // 3. Pre-resolve all real shadow hits once per active table entry on the zero-spawn persistent pool,
        // with lazy `own` path normalization and level-by-level parallel BFS for unknown intermediate dirs.
        struct PendingHit {
            idx: u32,
            num: u32,
            start: u32,
            cur_dir: String,
            rest_off: u32,
        }

        // Zero-alloc check whether `base_dir + "/" + name` matches `own` (already normalized & lowercased on Windows).
        #[inline]
        fn eq_joined_own(base: &str, name: &str, own: &str) -> bool {
            let b = base.trim_end_matches('/');
            let sep = usize::from(!b.is_empty());
            if b.len() + sep + name.len() != own.len() {
                return false;
            }
            let ob = own.as_bytes();
            if sep == 1 && ob[b.len()] != b'/' {
                return false;
            }
            if cfg!(windows) {
                b.eq_ignore_ascii_case(&own[..b.len()]) && name.eq_ignore_ascii_case(&own[b.len() + sep..])
            } else {
                b == &own[..b.len()] && name == &own[b.len() + sep..]
            }
        }

        #[inline]
        fn fill_key(buf: &mut String, s: &str) {
            buf.clear();
            buf.push_str(s);
            if cfg!(windows) {
                buf.make_ascii_lowercase();
            }
        }

        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16).max(1);
        let chunk_size = n_table.div_ceil(workers).max(1);
        let ranges: Vec<(usize, usize)> = (0..n_table)
            .step_by(chunk_size)
            .map(|s| (s, (s + chunk_size).min(n_table)))
            .collect();

        let raw_ref = &raw_headers;
        let dir_cache_ref = &dir_cache;
        let dir_to_num_ref = &dir_to_num;
        let num_to_dir_ref = &num_to_dir;
        let holders_ref = &holders;
        let get_listing_ref = &get_listing;

        let chunk_results: Vec<(Vec<Option<HeaderEnds<'a>>>, Vec<PendingHit>)> =
            crate::cas::parallel_map_bounded(&ranges, |&(start_idx, end_idx)| {
                let mut out_chunk: Vec<Option<HeaderEnds<'a>>> = Vec::with_capacity(end_idx - start_idx);
                let mut there_buf = String::with_capacity(256);
                let mut key_buf = String::with_capacity(64);
                let mut own_buf = String::with_capacity(256);
                let mut pend: Vec<PendingHit> = Vec::new();
                for idx in start_idx..end_idx {
                    let Some(hdr) = raw_ref[idx].as_ref() else {
                        out_chunk.push(None);
                        continue;
                    };
                    let p = table[idx];
                    let dir_num = if hdr.searched {
                        dir_cache_ref
                            .get(hdr.dir)
                            .and_then(|fd| dir_to_num_ref.get(fd))
                            .copied()
                            .unwrap_or(u32::MAX)
                    } else {
                        u32::MAX
                    };
                    let mut own_ready = false;
                    let mut hits: Vec<(u32, u32)> = Vec::new();
                    for &(start_u32, fe_u32) in &hdr.ends[..hdr.ends_len as usize] {
                        let start = start_u32 as usize;
                        let first_raw = &p[start..fe_u32 as usize];
                        let hlist = if cfg!(windows) {
                            fill_key(&mut key_buf, first_raw);
                            holders_ref.get(key_buf.as_str())
                        } else {
                            holders_ref.get(first_raw)
                        };
                        let Some(hlist) = hlist else { continue };
                        let name = &p[start..];
                        let slash = if (fe_u32 as usize) < p.len() { Some(fe_u32 as usize - start) } else { None };
                        for &(num, is_dir) in hlist {
                            let Some(sl) = slash else {
                                if is_dir || num == dir_num {
                                    continue;
                                }
                                if dir_num == u32::MAX {
                                    if !own_ready {
                                        own_buf = key(&full(build_dir, p));
                                        own_ready = true;
                                    }
                                    if eq_joined_own(&num_to_dir_ref[num as usize], name, &own_buf) {
                                        continue;
                                    }
                                }
                                hits.push((num, start_u32));
                                continue;
                            };
                            if !is_dir {
                                continue;
                            }
                            let base_dir = &num_to_dir_ref[num as usize];
                            if !own_ready {
                                own_buf = key(&full(build_dir, p));
                                own_ready = true;
                            }
                            if eq_joined_own(base_dir, name, &own_buf) {
                                continue;
                            }
                            // Walk all already-known intermediate directories in-worker (zero heap allocs)
                            // before falling back to BFS only when an unknown directory needs OS scanning.
                            there_buf.clear();
                            let bt = base_dir.trim_end_matches('/');
                            there_buf.push_str(bt);
                            if !bt.is_empty() {
                                there_buf.push('/');
                            }
                            there_buf.push_str(&name[..sl]);
                            let mut rest_off = start + sl + 1;
                            loop {
                                let known = dir_to_num_ref
                                    .get(there_buf.as_str())
                                    .map(|&n| get_listing_ref(n as usize))
                                    .or_else(|| pre_scanned.get(there_buf.as_str()));
                                let Some(listing) = known else {
                                    pend.push(PendingHit {
                                        idx: idx as u32,
                                        num,
                                        start: start_u32,
                                        cur_dir: there_buf.clone(),
                                        rest_off: rest_off as u32,
                                    });
                                    break;
                                };
                                let rest = &p[rest_off..];
                                if let Some(nsl) = rest.find('/') {
                                    let comp = &rest[..nsl];
                                    fill_key(&mut key_buf, comp);
                                    if listing.get(key_buf.as_str()).is_some_and(|i| i.is_dir) {
                                        there_buf.push('/');
                                        there_buf.push_str(comp);
                                        rest_off += nsl + 1;
                                        continue;
                                    }
                                    break;
                                } else {
                                    fill_key(&mut key_buf, rest);
                                    if listing.get(key_buf.as_str()).is_some_and(|i| !i.is_dir) {
                                        hits.push((num, start_u32));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    out_chunk.push(Some(HeaderEnds { dir: hdr.dir, dir_num, is_abs: hdr.is_abs, hits }));
                }
                (out_chunk, pend)
            });

        let mut table_headers: Vec<Option<HeaderEnds<'a>>> = Vec::with_capacity(n_table);
        let mut pending: Vec<PendingHit> = Vec::new();
        for (mut oc, mut pc) in chunk_results {
            table_headers.append(&mut oc);
            pending.append(&mut pc);
        }

        // Level-by-level BFS over remaining multi-component paths (max 4 levels).
        let mut extra_dirs_map: FxHashMap<String, DirListing> = FxHashMap::with_capacity_and_hasher(64, FxBuildHasher);
        let mut bfs_scans = 0usize;
        let mut bfs_key_buf = String::with_capacity(64);
        while !pending.is_empty() {
            let mut to_scan: Vec<String> = Vec::new();
            let mut seen_scan: FxHashSet<&str> = FxHashSet::with_capacity_and_hasher(64, FxBuildHasher);
            for item in &pending {
                let d = item.cur_dir.as_str();
                if !dir_to_num.contains_key(d)
                    && !pre_scanned.contains_key(d)
                    && !extra_dirs_map.contains_key(d)
                    && seen_scan.insert(d)
                {
                    to_scan.push(item.cur_dir.clone());
                }
            }
            if !to_scan.is_empty() {
                bfs_scans += to_scan.len();
                let scanned: Vec<DirListing> = crate::cas::parallel_map_bounded(&to_scan, |d| {
                    scan_dir_fast(d).unwrap_or_else(|| FxHashMap::with_capacity_and_hasher(0, FxBuildHasher))
                });
                for (d, listing) in to_scan.into_iter().zip(scanned.into_iter()) {
                    extra_dirs_map.insert(d, listing);
                }
            }

            let mut next_pending: Vec<PendingHit> = Vec::new();
            for item in pending {
                let listing = dir_to_num
                    .get(&item.cur_dir)
                    .map(|&n| get_listing(n as usize))
                    .or_else(|| pre_scanned.get(&item.cur_dir))
                    .or_else(|| extra_dirs_map.get(&item.cur_dir));
                let Some(listing) = listing else { continue };
                let rest = &table[item.idx as usize][item.rest_off as usize..];
                if let Some(sl) = rest.find('/') {
                    let comp = &rest[..sl];
                    fill_key(&mut bfs_key_buf, comp);
                    if listing.get(bfs_key_buf.as_str()).is_some_and(|i| i.is_dir) {
                        let mut next_dir = item.cur_dir;
                        next_dir.push('/');
                        next_dir.push_str(comp);
                        next_pending.push(PendingHit {
                            idx: item.idx,
                            num: item.num,
                            start: item.start,
                            cur_dir: next_dir,
                            rest_off: item.rest_off + sl as u32 + 1,
                        });
                    }
                } else {
                    fill_key(&mut bfs_key_buf, rest);
                    if listing.get(bfs_key_buf.as_str()).is_some_and(|i| !i.is_dir) {
                        if let Some(hdr) = table_headers[item.idx as usize].as_mut() {
                            hdr.hits.push((item.num, item.start));
                        }
                    }
                }
            }
            pending = next_pending;
        }
        if prof {
            eprintln!(
                "[profile:shadow_build] raw={:.1}ms collect_dirs={:.1}ms scan_missing={:.1}ms({}/{}, prescan={}) holders={:.1}ms hits={:.1}ms(bfs_scans={})",
                (tb1 - tb0).as_secs_f64() * 1000.0,
                (tb2 - tb1).as_secs_f64() * 1000.0,
                (tb3 - tb2).as_secs_f64() * 1000.0,
                missing_indices.len(),
                num_to_dir.len(),
                pre_scanned.len(),
                (tb4 - tb3).as_secs_f64() * 1000.0,
                tb4.elapsed().as_secs_f64() * 1000.0,
                bfs_scans,
            );
        }

        Self { table, table_headers, dir_to_num, written_to_num, num_to_dir_len: num_to_dir.len() }
    }

    /// Zero-allocation thread-safe check using reusable per-worker `ShadowScratch`.
    pub fn has_new_shadow_with_scratch<'b>(
        &self,
        build_dir: &str,
        inc_dirs: &'b [String],
        sources: &'b [String],
        dep_ids: &[u32],
        shadow_ids: &[u32],
        scratch: &mut ShadowScratch<'b>,
    ) -> bool
    where
        'a: 'b,
    {
        if inc_dirs.is_empty() {
            return false;
        }
        // Fast check: if no included header has any pre-resolved shadow hit anywhere, skip entirely.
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

        scratch.reset();
        for d in inc_dirs {
            if is_abs(d) {
                scratch.abs_inc.push(d.as_str());
            }
            if let Some(&num) = self.written_to_num.get(d.as_str()) {
                scratch.register(num as usize, d.as_str());
            } else {
                let fd = full(build_dir, d);
                if let Some(&num) = self.dir_to_num.get(&fd) {
                    scratch.register(num as usize, d.as_str());
                }
            }
        }
        for s in sources {
            if !is_abs(s) || scratch.abs_inc.iter().any(|d| s.starts_with(d)) {
                let sd = dirname(s);
                let fd = full(build_dir, sd);
                if let Some(&num) = self.dir_to_num.get(&fd) {
                    scratch.register(num as usize, sd);
                }
            }
        }
        for &id in dep_ids {
            if let Some(hdr) = &self.table_headers[id as usize] {
                if hdr.dir_num != u32::MAX {
                    let p = self.table[id as usize];
                    if !hdr.is_abs || scratch.abs_inc.iter().any(|d| p.starts_with(d)) {
                        scratch.register(hdr.dir_num as usize, hdr.dir);
                    }
                }
            }
        }

        let cur_gen = scratch.epoch;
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
                if scratch.dir_gen[num as usize] != cur_gen {
                    continue;
                }
                // Instant fast path: if no shadows were previously recorded, any active hit is new!
                if shadow_ids.is_empty() {
                    return true;
                }
                let slot = scratch.dir_slot[num as usize];
                let name = &p[start as usize..];
                let first_w = scratch.written_first[slot as usize];
                let cand = normalize(&join(first_w, name));
                if shadow_ids.binary_search_by(|&sid| self.table[sid as usize].cmp(cand.as_str())).is_err() {
                    return true;
                }
                for &(s, w) in &scratch.written_extra {
                    if s == slot {
                        let cand = normalize(&join(w, name));
                        if shadow_ids.binary_search_by(|&sid| self.table[sid as usize].cmp(cand.as_str())).is_err() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Convenience single-edge wrapper for tests and one-off calls.
    #[cfg(test)]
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
        let mut scratch = ShadowScratch::new(self.num_to_dir_len);
        self.has_new_shadow_with_scratch(build_dir, inc_dirs, sources, dep_ids, shadow_ids, &mut scratch)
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

        // Verify `scan_dir_fast` returns exact mtimes matching `std::fs::metadata` + `mtime_ns_of`.
        let first_dir = slashes(&base.join("first").to_string_lossy());
        let listing = scan_dir_fast(&first_dir).expect("scan_dir_fast on first/");
        let std_mt = crate::exec::mtime_ns_of(&std::fs::metadata(base.join("first/other.h")).unwrap());
        assert_eq!(listing.get("other.h").and_then(|i| i.mtime_ns), Some(std_mt));
        assert_eq!(listing.get("y.h").map(|i| i.is_dir), Some(true));

        // Verify zero-alloc `include_dirs_from_cmd` and parallel `ShadowIndex` + `DirSnapshot` parity.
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
        let mut snap = DirSnapshot::with_capacity_and_hasher(2, FxBuildHasher);
        snap.insert(normalize(&first_dir), listing);
        let idx = ShadowIndex::build(&base_s, &table, &dirs, &snap);
        // Without shadow_ids recorded, new shadows must trigger `true`.
        assert!(idx.has_new_shadow(&base_s, &dirs, &strings(&["src/a.c"]), &[0, 1, 2, 3], &[]));
        // With all 3 shadows recorded (sorted by table string), no new shadow -> `false`.
        assert!(!idx.has_new_shadow(&base_s, &dirs, &strings(&["src/a.c"]), &[0, 1, 2, 3], &[4, 5, 6]));

        let _ = std::fs::remove_dir_all(&base);
    }
}
