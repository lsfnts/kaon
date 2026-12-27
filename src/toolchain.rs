//! Compilers (Clang and GCC), and the checks that run them.

use crate::util::*;
use crate::json;
use crate::json::{Map, Value as Json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

pub const LANGS: &[&str] = &["c", "cpp", "objc", "objcpp"];
const LAUNCHERS: &[&str] = &["sccache", "ccache", "kache"];
/// Those that Kaon uses by itself without its own cache if they are in `PATH`, the best one first.
const DEFAULT_LAUNCHERS: &[&str] = &["sccache", "ccache"];

/// Lithify is part of Kaon, so a compiler that was given with it in front, as in `lithify clang`, is used directly.
pub fn without_lithify(mut cmd: Vec<String>) -> Vec<String> {
    if cmd.len() > 1 && stem(&slashes(&cmd[0])) == "lithify" {
        cmd.remove(0);
    }
    cmd
}

#[derive(Clone, Debug, PartialEq)]
pub struct Machine {
    pub system: String,
    pub cpu_family: String,
    pub cpu: String,
    pub endian: String,
}

impl Machine {
    /// The machine that Kaon runs on.
    pub fn build() -> Self {
        let system = match std::env::consts::OS {
            "macos" => "darwin",
            s => s,
        };
        Machine {
            system: system.into(),
            cpu_family: std::env::consts::ARCH.into(),
            cpu: std::env::consts::ARCH.into(),
            endian: if cfg!(target_endian = "big") { "big" } else { "little" }.into(),
        }
    }
    pub fn windows(&self) -> bool {
        matches!(self.system.as_str(), "windows" | "cygwin")
    }
    pub fn darwin(&self) -> bool {
        matches!(self.system.as_str(), "darwin" | "ios" | "tvos" | "watchos" | "visionos")
    }
}

/// Results of running compilers. Successes are shared by all build folders; failures may be due to something that isn't
/// installed yet, so they are only kept with the build folder, and `setup --clearcache` drops them.
pub struct Cache {
    local: RefCell<Map<String, Json>>,
    shared: RefCell<Map<String, Json>>,
    local_path: String,
    shared_path: Option<String>,
    changed: RefCell<bool>,
    pub hits: RefCell<(u32, u32)>,
}

impl Cache {
    pub fn load(private_dir: &str) -> Self {
        let base = if WINDOWS {
            std::env::var("LOCALAPPDATA").ok()
        } else {
            std::env::var("XDG_CACHE_HOME").ok().or(std::env::var("HOME").ok().map(|h| h + "/.cache"))
        };
        let shared_path = base.map(|b| format!("{}/kaon/checks.json", slashes(&b)));
        let get = |p: &str| {
            let text = read(p).ok()?;
            json::from_str::<Map<String, Json>>(&text).ok()
        };
        let local_path = format!("{private_dir}/checks.json");
        Cache {
            local: RefCell::new(get(&local_path).unwrap_or_default()),
            shared: RefCell::new(shared_path.as_deref().and_then(get).unwrap_or_default()),
            local_path,
            shared_path,
            changed: RefCell::new(false),
            hits: RefCell::new((0, 0)),
        }
    }

    pub fn clear(&self) {
        self.local.borrow_mut().clear();
        self.shared.borrow_mut().clear();
        *self.changed.borrow_mut() = true;
    }

    /// Runs a program that only tells about itself, unless the answer is known.
    pub fn ask(&self, cmd: &[String]) -> Result<Output, String> {
        let key = sha1(&stamp_of(cmd, &cmd[0]));
        if let Some(o) = self.get(&key) {
            return Ok(o);
        }
        let o = run_readonly(cmd, "", &[], None)?;
        self.put(&key, &o);
        Ok(o)
    }

    pub fn save(&self) {
        if !self.changed.replace(false) {
            return;
        }
        // Atomic PID-suffixed merge-on-write so parallel Kaon runs across repos never corrupt shared checks.json.
        let put = |p: &str, m: &Map<String, Json>, merge: bool| {
            let mut final_map = if merge {
                read(p).ok().and_then(|t| json::from_str::<Map<String, Json>>(&t).ok()).unwrap_or_default()
            } else {
                Map::new()
            };
            for (k, v) in m {
                final_map.insert(k.clone(), v.clone());
            }
            let parent = dirname(p);
            if !parent.is_empty() {
                let _ = mkdir(parent);
            }
            let tmp = format!("{p}.tmp.{}", std::process::id());
            if std::fs::write(&tmp, Json::Object(final_map).to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, p);
                let _ = std::fs::remove_file(&tmp);
            }
        };
        put(&self.local_path, &self.local.borrow(), false);
        if let Some(p) = &self.shared_path {
            put(p, &self.shared.borrow(), true);
        }
    }

    pub fn get(&self, key: &str) -> Option<Output> {
        let find = |m: &Map<String, Json>| {
            let v = m.get(key)?;
            Some(Output {
                code: v[0].as_i64()? as i32,
                out: v[1].as_str()?.to_string(),
                err: v[2].as_str()?.to_string(),
            })
        };
        let hit = find(&self.local.borrow()).or_else(|| find(&self.shared.borrow()));
        let mut n = self.hits.borrow_mut();
        if hit.is_some() { n.0 += 1 } else { n.1 += 1 }
        hit
    }

    pub fn put(&self, key: &str, o: &Output) {
        let map = if o.code == 0 { &self.shared } else { &self.local };
        map.borrow_mut().insert(key.to_string(), json!([o.code, o.out, o.err]));
        *self.changed.borrow_mut() = true;
    }
}

pub struct Compiler {
    pub lang: &'static str,
    /// The command to compile with, with its launcher.
    pub cmd: Vec<String>,
    /// The command to link with, without a launcher.
    pub link_cmd: Vec<String>,
    /// `clang` or `gcc`.
    pub id: &'static str,
    pub version: String,
    pub full_version: String,
    pub linker_id: String,
    pub lib_dirs: Vec<String>,
    pub defines: HashMap<String, String>,
    /// Whether the C++ library is GCC's, not LLVM's.
    pub libstdcxx: bool,
    /// Whether it is LLVM's. With Microsoft's ABI, it may be neither.
    pub libcxx: bool,
    pub host: Machine,
    /// Distinguishes this compiler from others, and from other versions of itself.
    stamp: String,
    cache: Rc<Cache>,
}

/// What a check has to get through.
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Preprocess,
    Compile,
    Link,
}

/// Identifies a command and the version of the program in it.
fn stamp_of(cmd: &[String], program: &str) -> String {
    let path = which(program).unwrap_or_default();
    // A shim or link stays the same when it leads to another compiler.
    let real = std::fs::canonicalize(&path).unwrap_or_default();
    let time = |p: &std::path::Path| std::fs::metadata(p).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
    let behind = llvm_behind(&path).map(|p| time(p.as_ref()));
    format!("{cmd:?} {real:?} {:?} {behind:?}", time(&real))
}

pub fn lang_name(l: &str) -> &'static str {
    match l {
        "c" => "C",
        "cpp" => "C++",
        "objc" => "Objective-C",
        _ => "Objective-C++",
    }
}

/// The language of a source file, from its extension.
pub fn lang_of(file: &str) -> Option<&'static str> {
    Some(match ext(file) {
        "c" => "c",
        "cpp" | "cc" | "cxx" | "c++" | "C" | "cppm" | "ixx" | "ccm" | "cxxm" | "mxx" => "cpp",
        "m" => "objc",
        "mm" => "objcpp",
        "rs" => "rust",
        // Assembly and LLVM's IR are compiled by the C compiler, or else the C++ one.
        "s" | "S" | "sx" | "ll" => "asm",
        _ => return None,
    })
}

pub fn is_object(f: &str) -> bool {
    matches!(ext(f), "o" | "obj" | "res")
}

pub fn is_library(f: &str) -> bool {
    matches!(ext(f), "a" | "lib" | "so" | "dylib" | "dll" | "rlib")
}

/// What a compiler is for: a build for this machine or for another one, or in the latter case, programs that run while
/// building.
#[derive(Clone, Copy, PartialEq)]
pub enum Purpose {
    Native,
    Cross,
    ForBuild,
}

impl Compiler {
    /// Finds the compiler for a language: `given` from a machine file, the environment, xclang, or the usual names.
    pub fn detect(
        lang: &'static str,
        given: Option<Vec<String>>,
        host: &Machine,
        purpose: Purpose,
        cache: &Rc<Cache>,
        platform_stdlib: bool,
    ) -> Result<Compiler, String> {
        let var = match lang {
            "c" => "CC",
            "cpp" => "CXX",
            "objc" => "OBJC",
            _ => "OBJCXX",
        };
        let from_env = || {
            let v = match purpose {
                Purpose::Native => std::env::var(var),
                Purpose::Cross => return None,
                Purpose::ForBuild => std::env::var(format!("{var}_FOR_BUILD")),
            };
            let v = v.ok().filter(|v| !v.trim().is_empty())?;
            Some(v.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        };
        let candidates: Vec<Vec<String>> = if let Some(c) = given.or_else(from_env) {
            vec![c]
        } else if purpose == Purpose::Cross {
            return Err(format!("the cross file doesn't name a {} compiler (`{lang}` in [binaries])", lang_name(lang)));
        } else {
            let names: &[&str] = match (lang, WINDOWS) {
                ("c" | "objc", true) => &["gcc", "clang"],
                (_, true) => &["g++", "clang++"],
                ("c" | "objc", false) => &["cc", "gcc", "clang"],
                (_, false) => &["c++", "g++", "clang++"],
            };
            let embedded_disabled = std::env::var("LITHIFY_DISABLE").ok().as_deref() == Some("1")
                || std::env::var("KAON_NO_CACHE").ok().as_deref() == Some("1");
            let launcher = DEFAULT_LAUNCHERS.iter().find(|l| embedded_disabled && which(l).is_some());
            let xclang = crate::xclang::tool(if matches!(lang, "c" | "objc") { "clang" } else { "clang++" });
            xclang
                .into_iter()
                .chain(names.iter().filter(|n| which(n).is_some()).map(|n| n.to_string()))
                .map(|n| launcher.iter().map(|l| l.to_string()).chain([n]).collect())
                .collect()
        };
        let mut errors = Vec::new();
        for cmd in candidates {
            match Self::probe(lang, cmd.clone(), host, cache, platform_stdlib) {
                Ok(c) => return Ok(c),
                Err(e) => errors.push(format!("{}: {e}", cmd.join(" "))),
            }
        }
        if errors.is_empty() {
            errors.push("There is no xclang, and Clang or GCC isn't in PATH".into());
        }
        Err(format!("no {} compiler found. {}", lang_name(lang), errors.join("; ")))
    }

    fn probe(
        lang: &'static str,
        cmd: Vec<String>,
        host: &Machine,
        cache: &Rc<Cache>,
        platform_stdlib: bool,
    ) -> Result<Compiler, String> {
        let cmd = without_lithify(cmd);
        let has_launcher = cmd.len() > 1 && LAUNCHERS.contains(&stem(&slashes(&cmd[0])));
        let mut link_cmd = cmd[usize::from(has_launcher)..].to_vec();
        if which(&link_cmd[0]).is_none() {
            return Err("not found".into());
        }
        let mut cmd = cmd;
        if has_launcher {
            cmd[0] = which(&cmd[0]).ok_or_else(|| format!("{} isn't in PATH", cmd[0]))?;
        }
        if platform_stdlib
            && crate::xclang::tool_for(&link_cmd[0], "clang").is_some()
            && !link_cmd.iter().any(|a| a.starts_with("-stdlib="))
        {
            cmd.push("-stdlib=platform".into());
            link_cmd.push("-stdlib=platform".into());
        }
        let mut c = Compiler {
            lang,
            link_cmd: link_cmd.clone(),
            cmd,
            id: "",
            version: String::new(),
            full_version: String::new(),
            linker_id: String::new(),
            lib_dirs: vec![],
            defines: HashMap::new(),
            libstdcxx: false,
            libcxx: false,
            host: host.clone(),
            stamp: stamp_of(&link_cmd, &link_cmd[0]),
            cache: cache.clone(),
        };
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let version = c.cached(&args(&["--version"]), None)?;
        let first = version.out.lines().next().unwrap_or("").to_string();
        c.id = if version.out.contains("Free Software Foundation") {
            "gcc"
        } else if first.contains("clang") && !version.out.contains("CL.EXE COMPATIBILITY") {
            "clang"
        } else {
            return Err(format!("not Clang or GCC, which are the ones Kaon knows (`{first}`)"));
        };
        // The version is the first thing with a number and a dot, after what is in brackets in GCC's case.
        let after = if c.id == "gcc" { first.rsplit(')').next().unwrap_or(&first) } else { &first };
        let word = after.split_whitespace().find(|w| w.contains('.') && w.starts_with(|c: char| c.is_ascii_digit()));
        c.version = word.unwrap_or("0").split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap().to_string();
        c.full_version = first;
        let x = match lang {
            "c" => "c",
            "cpp" => "c++",
            "objc" => "objective-c",
            _ => "objective-c++",
        };
        let macros = args(&["-x", x, "-E", "-dM", "-"]);
        let dirs_args = args(&["--print-search-dirs"]);
        let linker_args = args(&["-Wl,--version"]);
        let is_cpp = lang == "cpp" || lang == "objcpp";
        // Run all uncached independent compiler probes in parallel.
        let mut probe_specs: Vec<(&[String], Option<&str>)> = vec![
            (&macros, Some("")),
            (&dirs_args, None),
            (&linker_args, None),
        ];
        if is_cpp {
            probe_specs.push((&macros, Some("#include <version>\n")));
        }
        let probed = c.cached_batch(&probe_specs)?;
        for l in probed[0].out.lines() {
            if let Some(d) = l.strip_prefix("#define ") {
                let (k, v) = d.split_once(' ').unwrap_or((d, ""));
                c.defines.insert(k.to_string(), v.to_string());
            }
        }
        if is_cpp {
            // The headers of the C++ library say which one it is.
            c.libstdcxx = probed[3].out.contains("#define __GLIBCXX__ ");
            c.libcxx = probed[3].out.contains("#define _LIBCPP_VERSION ");
        }
        if let Some(l) = probed[1].out.lines().find_map(|l| l.strip_prefix("libraries:")) {
            let l = l.trim_start_matches([' ', '=']);
            for d in std::env::split_paths(l) {
                let d = normalize(&slashes(&d.to_string_lossy()));
                if is_dir(&d) && !c.lib_dirs.contains(&d) {
                    c.lib_dirs.push(d);
                }
            }
        }
        let text = format!("{}{}", probed[2].out, probed[2].err);
        c.linker_id = if text.contains("LLD") {
            "ld.lld"
        } else if text.contains("mold") {
            "ld.mold"
        } else if text.contains("GNU gold") {
            "ld.gold"
        } else if c.host.darwin() {
            "ld64"
        } else {
            "ld.bfd"
        }
        .into();
        Ok(c)
    }

    fn key(&self, args: &[String], input: Option<&str>) -> String {
        sha1(&format!("{} {args:?} {input:?}", self.stamp))
    }

    /// Runs several read-only compiler queries in parallel, reusing cached results.
    fn cached_batch(&self, specs: &[(&[String], Option<&str>)]) -> Result<Vec<Output>, String> {
        let mut results: Vec<Option<Output>> = vec![None; specs.len()];
        let mut todo: Vec<(usize, String)> = Vec::new();
        for (idx, (args, input)) in specs.iter().enumerate() {
            let key = self.key(args, *input);
            match self.cache.get(&key) {
                Some(o) => results[idx] = Some(o),
                None => todo.push((idx, key)),
            }
        }
        if !todo.is_empty() {
            let link_cmd = &self.link_cmd;
            let outputs: Vec<Result<Output, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = todo
                    .iter()
                    .map(|&(idx, _)| {
                        let (args, input) = specs[idx];
                        s.spawn(move || {
                            let cmd: Vec<String> = link_cmd.iter().chain(args).cloned().collect();
                            run_readonly(&cmd, "", &[("LC_ALL".into(), "C".into())], input)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for ((idx, key), res) in todo.into_iter().zip(outputs) {
                let o = res?;
                self.cache.put(&key, &o);
                results[idx] = Some(o);
            }
        }
        Ok(results.into_iter().map(|o| o.unwrap()).collect())
    }

    /// Runs the compiler, or takes the result from the cache.
    fn cached(&self, args: &[String], input: Option<&str>) -> Result<Output, String> {
        let key = self.key(args, input);
        if let Some(o) = self.cache.get(&key) {
            return Ok(o);
        }
        let cmd: Vec<String> = self.link_cmd.iter().chain(args).cloned().collect();
        let o = run_readonly(&cmd, "", &[("LC_ALL".into(), "C".into())], input)?;
        self.cache.put(&key, &o);
        Ok(o)
    }

    /// What a macro stands for after `prefix`, with the macros in it replaced too. `None` if it isn't defined.
    pub fn macro_value(&self, name: &str, prefix: &str, args: &[String]) -> Result<Option<String>, String> {
        let x = match self.lang {
            "c" => "c",
            "cpp" => "c++",
            "objc" => "objective-c",
            _ => "objective-c++",
        };
        let mut all: Vec<String> = ["-x", x, "-E", "-P", "-"].iter().map(|s| s.to_string()).collect();
        all.extend(args.iter().cloned());
        let code = format!("{prefix}\n#ifdef {name}\n\"kaon value\"\n{name}\n#endif\n");
        let o = self.cached(&all, Some(&code))?;
        if o.code != 0 {
            return Err(format!("this doesn't compile: {prefix}\n{}", o.err));
        }
        let Some((_, value)) = o.out.split_once("\"kaon value\"") else { return Ok(None) };
        let mut value: String = value.split_whitespace().collect::<Vec<_>>().join(" ");
        // Strings next to each other are one string.
        while let Some(at) = value.find("\" \"") {
            value.replace_range(at..at + 3, "");
        }
        Ok(Some(value))
    }

    /// Runs several checks at the same time. Returns whether each succeeded.
    pub fn check_all(&self, code: &str, mode: Mode, sets: &[Vec<String>], tmp: &str) -> Result<Vec<bool>, String> {
        let suffix = match self.lang {
            "c" => "c",
            "cpp" => "cpp",
            "objc" => "m",
            _ => "mm",
        };
        let mut results = vec![None; sets.len()];
        let mut todo = Vec::new();
        for (i, extra) in sets.iter().enumerate() {
            let mut key_args = extra.clone();
            key_args.push(format!("mode {}", mode as u8));
            let key = self.key(&key_args, Some(code));
            match self.cache.get(&key) {
                Some(o) => results[i] = Some(o.code == 0),
                None => todo.push((i, key)),
            }
        }
        if !todo.is_empty() {
            mkdir(tmp)?;
            let src = format!("{tmp}/check.{suffix}");
            std::fs::write(&src, code).map_err(|e| format!("can't write {src}: {e}"))?;
            let link_cmd = &self.link_cmd;
            let run_one = |i: usize| {
                let out = format!("{tmp}/check{i}.out");
                let mut cmd = link_cmd.clone();
                cmd.push(src.clone());
                match mode {
                    Mode::Preprocess => cmd.push("-E".into()),
                    Mode::Compile => cmd.push("-c".into()),
                    Mode::Link => {}
                }
                cmd.extend(["-o".to_string(), out.clone()]);
                cmd.extend(sets[i].iter().cloned());
                let r = run_readonly(&cmd, tmp, &[("LC_ALL".into(), "C".into())], None);
                let _ = std::fs::remove_file(&out);
                r
            };
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
            for chunk in todo.chunks(threads) {
                let outputs: Vec<_> = std::thread::scope(|s| {
                    let run_one = &run_one;
                    let jobs: Vec<_> = chunk.iter().map(|(i, _)| s.spawn(move || run_one(*i))).collect();
                    jobs.into_iter().map(|j| j.join().unwrap()).collect()
                });
                for ((i, key), o) in chunk.iter().zip(outputs) {
                    let o = o?;
                    self.cache.put(key, &o);
                    results[*i] = Some(o.code == 0);
                }
            }
            let _ = std::fs::remove_file(&src);
        }
        Ok(results.into_iter().map(|r| r.unwrap()).collect())
    }

    /// Whether it makes code for Microsoft's ABI, which has another linker.
    pub fn msvc(&self) -> bool {
        self.defines.contains_key("_MSC_VER")
    }

    /// Whether it is xclang's, which has libraries and tools of its own.
    pub fn xclang(&self) -> bool {
        crate::xclang::tool_for(&self.link_cmd[0], "clang").is_some()
    }

    pub fn stamp(&self) -> &str {
        &self.stamp
    }

    /// The directory where Clang keeps this target's `compiler-rt` libraries.
    pub fn runtime_dir(&self) -> Option<String> {
        if self.id != "clang" {
            return None;
        }
        let o = self.cached(&["-print-runtime-dir".to_string()], None).ok()?;
        let dir = normalize(&slashes(o.out.trim()));
        (o.code == 0 && !dir.is_empty() && is_dir(&dir)).then_some(dir)
    }

    /// The file that says where the C++ library has the sources of its modules, as for `import std`.
    pub fn module_manifest(&self) -> Option<String> {
        if self.id != "clang" {
            return None;
        }
        let o = self.cached(&["-print-library-module-manifest-path".to_string()], None).ok()?;
        let said = normalize(&slashes(o.out.trim()));
        if o.code == 0 && is_abs(&said) && is_file(&said) {
            return Some(said);
        }
        // Microsoft's STL puts modules/modules.json next to the include/ folder that holds <version>.
        if self.msvc()
            && let Ok(o) = self.cached(&["-x".into(), "c++".into(), "-E".into(), "-".into()], Some("#include <version>\n"))
            && o.code == 0
        {
            for line in o.out.lines() {
                if let Some(rest) = line.strip_prefix("# ")
                    && let Some((_, after_num)) = rest.split_once(" \"")
                    && let Some((inc_path, _)) = after_num.split_once('"')
                {
                    let p = normalize(&slashes(inc_path));
                    if basename(&p).eq_ignore_ascii_case("version") {
                        let toolset = dirname(dirname(&p));
                        let manifest = normalize(&join(toolset, "modules/modules.json"));
                        if is_file(&manifest) {
                            return Some(manifest);
                        }
                    }
                }
            }
        }
        // Clang doesn't find xclang's for Microsoft's ABI, where the library may also be Microsoft's.
        if !self.libcxx {
            return None;
        }
        let target = self.link_cmd.iter().find_map(|a| a.strip_prefix("--target="))?;
        let tree = dirname(dirname(&which(&self.link_cmd[0])?)).to_string();
        Some(format!("{tree}/{target}/lib/libc++.modules.json")).filter(|p| self.xclang() && is_file(p))
    }

    /// xclang's C++ library that AddressSanitizer knows: its headers, and what to link with instead of the usual one.
    /// With Microsoft's ABI, the headers name the library.
    pub fn asan_library(&self) -> Option<(String, Option<String>)> {
        if !self.libcxx || !self.xclang() || self.link_cmd.iter().any(|a| a == "-stdlib=platform") {
            return None;
        }
        let dir = format!("{}/asan", dirname(&self.module_manifest()?));
        let (include, lib) = (format!("{dir}/include"), format!("{dir}/libc++.a"));
        let lib = Some(lib).filter(|l| is_file(l));
        (is_dir(&include) && (lib.is_some() || self.msvc())).then_some((include, lib))
    }

    pub fn check(&self, code: &str, mode: Mode, args: &[String], tmp: &str) -> Result<bool, String> {
        Ok(self.check_all(code, mode, &[args.to_vec()], tmp)?[0])
    }

    /// Which of these argument lists the compiler accepts, for compiling or linking.
    pub fn supported(&self, sets: &[Vec<String>], linking: bool, tmp: &str) -> Result<Vec<bool>, String> {
        let sets: Vec<Vec<String>> = sets
            .iter()
            .map(|args| {
                let mut all: Vec<String> = match self.id {
                    "clang" => vec!["-Werror=unknown-warning-option", "-Werror=ignored-optimization-argument"],
                    _ => vec!["-Werror=attributes"],
                }
                .iter()
                .map(|s| s.to_string())
                .collect();
                if self.id == "clang" && !linking {
                    all.push("-Werror=unused-command-line-argument".into());
                }
                if linking {
                    let fatal = if self.host.darwin() {
                        "-Wl,-fatal_warnings"
                    } else if self.msvc() {
                        "-Wl,-WX"
                    } else {
                        "-Wl,--fatal-warnings"
                    };
                    all.push(fatal.into());
                }
                for a in args {
                    // An unknown `-Wno-` is only reported along with another problem: check its opposite.
                    match a.strip_prefix("-Wno-") {
                        Some(w) if !w.starts_with("attributes=") && !w.starts_with("error=") => {
                            all.push(format!("-W{w}"));
                        }
                        _ => all.push(a.clone()),
                    }
                }
                all
            })
            .collect();
        let (code, mode) = if linking {
            ("int main(void) { return 0; }\n", Mode::Link)
        } else {
            ("extern int i;\nint i;\n", Mode::Compile)
        };
        self.check_all(code, mode, &sets, tmp)
    }

    /// The library files that `-lname` may stand for: a static one and a shared one.
    pub fn library_files(&self, name: &str, dirs: &[String]) -> Vec<String> {
        let patterns: [&[&str]; 2] = if self.host.windows() {
            [&["lib*.a", "*.lib"], &["lib*.dll.a", "*.dll.a", "lib*.dll", "*.dll"]]
        } else if self.host.darwin() {
            [&["lib*.a"], &["lib*.dylib", "lib*.tbd"]]
        } else {
            [&["lib*.a"], &["lib*.so"]]
        };
        let find = |names: &[&str]| {
            dirs.iter().find_map(|d| {
                let mut paths = names.iter().map(|p| format!("{d}/{}", p.replace('*', name)));
                paths.find(|p| is_file(p))
            })
        };
        let mut out: Vec<String> = patterns.iter().filter_map(|p| find(p)).collect();
        out.dedup();
        out
    }

    /// The arguments to link with a library, or `None` if there is none.
    pub fn find_library(
        &self,
        name: &str,
        dirs: &[String],
        static_only: bool,
        tmp: &str,
    ) -> Result<Option<Vec<String>>, String> {
        if !dirs.is_empty() || static_only {
            let all: Vec<String> = dirs.iter().chain(&self.lib_dirs).cloned().collect();
            let files = self.library_files(name, &all);
            let found = files.into_iter().find(|f| !static_only || matches!(ext(f), "a" | "lib"));
            return Ok(found.map(|f| vec![f]));
        }
        let args = vec![format!("-l{name}")];
        // Finding the file is enough, and much faster than linking.
        if !self.library_files(name, &self.lib_dirs).is_empty() {
            return Ok(Some(args));
        }
        let ok = self.check("int main(void) { return 0; }\n", Mode::Link, &args, tmp)?;
        Ok(ok.then_some(args))
    }

    pub fn object_suffix(&self) -> &'static str {
        if self.host.windows() { "obj" } else { "o" }
    }

    pub fn warning_args(&self, level: &str) -> Vec<&'static str> {
        match level {
            "1" => vec!["-Wall", "-Winvalid-pch"],
            "2" => vec!["-Wall", "-Winvalid-pch", "-Wextra"],
            "3" => vec!["-Wall", "-Winvalid-pch", "-Wextra", "-Wpedantic"],
            "everything" if self.id == "clang" => vec!["-Weverything"],
            "everything" => vec!["-Wall", "-Winvalid-pch", "-Wextra", "-Wpedantic"],
            _ => vec![],
        }
    }
}
