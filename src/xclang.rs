//! Built-in xclang / standard Clang-LLVM toolchain integration for Kaon.
//!
//! Generates Kaon native files, cross files, and inheritable profiles directly in Rust
//! (zero Node/external dependencies), and reports discovered Clang/LLVM toolchain info.

use crate::clang_sema::toolchain_summary;
use crate::interp::Interp;
use crate::toolchain::{Compiler, Machine};
use crate::util::*;
use crate::value_of;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

const TOOLCHAIN_USAGE: &str = "\
usage:
  kaon toolchain xclang --target <TRIPLE> [--tree <DIR>] [--ndk <DIR>] [--sysroot <DIR>]
                        [--android-api <N>] [--native] [--inherits <PROFILE>]
                        [--thinlto | --full-lto] [--wpd] [--no-exceptions] [--no-rtti]
                        [--native-arch] [-o|--out <FILE>]
  kaon toolchain info [--json]

Generate a Kaon native file, cross file, or profile for an xclang (or Android NDK / Clang) tree.
If --tree is omitted, Kaon checks $XCLANG_ROOT, $KAON_LLVM_DIR, ~/.local/xclang (or the Android NDK
prebuilt LLVM tree when targeting Android).
";

#[derive(Clone, Debug, PartialEq, Eq)]
struct TargetMeta {
    system: &'static str,
    cpu_family: &'static str,
    cpu: &'static str,
    is_windows: bool,
    is_msvc: bool,
    is_musl: bool,
    is_android: bool,
}

fn parse_target(triple: &str) -> TargetMeta {
    let cpu_family = if triple.starts_with("aarch64") || triple.starts_with("arm64") {
        "aarch64"
    } else if triple.starts_with("wasm32") {
        "wasm32"
    } else if triple.starts_with("riscv64") {
        "riscv64"
    } else if triple.starts_with("arm") {
        "arm"
    } else if triple.starts_with("i686") || triple.starts_with("i386") || triple.starts_with("x86-") {
        "x86"
    } else {
        "x86_64"
    };
    let is_windows = triple.contains("windows") || triple.contains("mingw");
    let is_msvc = triple.contains("msvc");
    let is_musl = triple.contains("musl");
    let is_android = triple.contains("android");
    let system = if is_windows {
        "windows"
    } else if is_android {
        "android"
    } else if triple.contains("darwin") {
        "darwin"
    } else if triple.contains("emscripten") {
        "emscripten"
    } else if triple.contains("wasi") {
        "wasi"
    } else {
        "linux"
    };
    TargetMeta { system, cpu_family, cpu: cpu_family, is_windows, is_msvc, is_musl, is_android }
}

/// Normalizes an Android triple so it always carries an API level suffix (default 29).
fn normalize_android_triple(triple: &str, api: Option<u32>) -> String {
    if !triple.contains("android") {
        return triple.to_string();
    }
    let has_digits = triple.as_bytes().last().is_some_and(|b| b.is_ascii_digit());
    if let Some(level) = api {
        let base = triple.trim_end_matches(|c: char| c.is_ascii_digit());
        format!("{base}{level}")
    } else if has_digits {
        triple.to_string()
    } else {
        format!("{triple}29")
    }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "/").replace('\'', "\\'"))
}

fn quote_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| quote(s)).collect::<Vec<_>>().join(", "))
}

#[derive(Clone, Debug, Default)]
pub struct XclangConfig {
    pub tree: String,
    pub target: String,
    pub sysroot: Option<String>,
    pub android_api: Option<u32>,
    pub inherits: Option<String>,
    pub native: bool,
    pub thinlto: bool,
    pub full_lto: bool,
    pub wpd: bool,
    pub no_exceptions: bool,
    pub no_rtti: bool,
    pub native_arch: bool,
    pub host_exe: &'static str,
}

pub fn render_machine_file(cfg: &XclangConfig) -> String {
    let tree = slashes(&cfg.tree).trim_end_matches('/').to_string();
    let bin = |name: &str| format!("{tree}/bin/{name}{}", cfg.host_exe);
    let effective_target = normalize_android_triple(&cfg.target, cfg.android_api);
    let meta = parse_target(&effective_target);
    let gnu_lld = !meta.is_msvc
        && meta.system != "darwin"
        && meta.system != "emscripten"
        && meta.system != "wasi";

    let mut c_args = vec![format!("--target={effective_target}")];
    let mut cpp_args = vec![format!("--target={effective_target}")];
    let mut link_args = vec![format!("--target={effective_target}")];

    if let Some(ref sr) = cfg.sysroot {
        let sr_norm = slashes(sr).trim_end_matches('/').to_string();
        let flag = format!("--sysroot={sr_norm}");
        c_args.push(flag.clone());
        cpp_args.push(flag.clone());
        link_args.push(flag);
    }
    if meta.is_android {
        c_args.push("-fPIC".into());
        cpp_args.push("-fPIC".into());
    }

    if cfg.native_arch {
        c_args.push("-march=native".into());
        cpp_args.push("-march=native".into());
    }
    let uses_lto = cfg.thinlto || cfg.full_lto;
    let emits_lld_flags = gnu_lld || (uses_lto && !meta.is_msvc && meta.system != "emscripten" && meta.system != "wasi");
    if emits_lld_flags {
        link_args.push("-fuse-ld=lld".into());
    }
    if cfg.full_lto {
        c_args.push("-flto=full".into());
        cpp_args.push("-flto=full".into());
        link_args.push("-flto=full".into());
    } else if cfg.thinlto {
        c_args.push("-flto=thin".into());
        cpp_args.push("-flto=thin".into());
        link_args.push("-flto=thin".into());
    }
    if uses_lto {
        if cfg.wpd {
            cpp_args.push("-fsplit-lto-unit".into());
            cpp_args.push("-fwhole-program-vtables".into());
            cpp_args.push("-fvisibility=hidden".into());
            cpp_args.push("-fvisibility-inlines-hidden".into());
        } else if cfg.thinlto && !cfg.full_lto {
            c_args.push("-fno-split-lto-unit".into());
            cpp_args.push("-fno-split-lto-unit".into());
        }
        if !meta.is_msvc && meta.system != "emscripten" && meta.system != "wasi" {
            link_args.push("-Wl,--lto-O3".into());
            link_args.push("-Wl,--lto-CGO3".into());
            link_args.push("-Wl,-mllvm,-enable-ext-tsp-block-placement=true".into());
            link_args.push("-Wl,-mllvm,-hot-cold-split=true".into());
            if cfg.full_lto {
                link_args.push("-Wl,--lto-partitions=8".into());
            } else {
                link_args.push("-Wl,-mllvm,-import-instr-limit=150".into());
                if gnu_lld {
                    link_args.push("-Wl,--thinlto-jobs=all".into());
                }
            }
            if gnu_lld {
                link_args.push("-Wl,--threads=all".into());
            }
            if meta.system == "linux" || meta.is_android {
                link_args.push("-Wl,--call-graph-profile-sort=cdsort".into());
            }
        }
    }
    if cfg.no_exceptions {
        cpp_args.push("-fno-exceptions".into());
    }
    if cfg.no_rtti {
        cpp_args.push("-fno-rtti".into());
    }
    if gnu_lld {
        link_args.push("-Wl,--icf=safe".into());
        link_args.push("-Wl,--gc-sections".into());
    }
    if meta.is_musl {
        link_args.push("-static".into());
    }

    let mut lines = vec![
        format!("# Generated by kaon toolchain xclang for {}", cfg.target),
        String::new(),
    ];

    if let Some(ref base) = cfg.inherits {
        lines.push("[profile]".into());
        lines.push(format!("inherits = {}", quote(base)));
        lines.push(String::new());
    }

    lines.push("[binaries]".into());
    lines.push(format!("c = {}", quote(&bin("clang"))));
    lines.push(format!("cpp = {}", quote(&bin("clang++"))));
    lines.push(format!("ar = {}", quote(&bin(if meta.is_msvc { "llvm-lib" } else { "llvm-ar" }))));
    lines.push(format!("strip = {}", quote(&bin("llvm-strip"))));
    lines.push(format!("clang-scan-deps = {}", quote(&bin("clang-scan-deps"))));
    if meta.is_windows {
        lines.push(format!("windres = {}", quote(&bin("llvm-windres"))));
    }

    lines.push(String::new());
    lines.push("[built-in options]".into());
    lines.push(format!("c_args = {}", quote_list(&c_args)));
    lines.push(format!("cpp_args = {}", quote_list(&cpp_args)));
    lines.push(format!("c_link_args = {}", quote_list(&link_args)));
    lines.push(format!("cpp_link_args = {}", quote_list(&link_args)));

    if !cfg.native {
        if meta.is_android || cfg.sysroot.is_some() {
            lines.push(String::new());
            lines.push("[properties]".into());
            if meta.is_android {
                lines.push("needs_exe_wrapper = true".into());
            }
            if let Some(ref sr) = cfg.sysroot {
                let sr_norm = slashes(sr).trim_end_matches('/').to_string();
                lines.push(format!("sys_root = {}", quote(&sr_norm)));
            }
        }
        lines.push(String::new());
        lines.push("[host_machine]".into());
        lines.push(format!("system = {}", quote(meta.system)));
        lines.push(format!("cpu_family = {}", quote(meta.cpu_family)));
        lines.push(format!("cpu = {}", quote(meta.cpu)));
        lines.push("endian = 'little'".into());
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn discover_xclang_tree() -> Option<String> {
    for env_key in ["XCLANG_ROOT", "KAON_LLVM_DIR"] {
        if let Ok(v) = std::env::var(env_key) {
            let p = normalize(&slashes(&v));
            if !p.is_empty() && Path::new(&join(&p, "bin")).is_dir() {
                return Some(p);
            }
        }
    }
    let home = if cfg!(windows) { std::env::var("USERPROFILE").ok() } else { std::env::var("HOME").ok() };
    if let Some(h) = home {
        let cand = normalize(&slashes(&format!("{h}/.local/xclang")));
        if Path::new(&join(&cand, "bin")).is_dir() {
            return Some(cand);
        }
    }
    None
}

/// Resolves the LLVM prebuilt directory (`<ndk>/toolchains/llvm/prebuilt/<host>`) from an NDK root.
fn resolve_ndk_prebuilt(ndk_root: &str) -> Option<String> {
    let prebuilt = join(&normalize(&slashes(ndk_root)), "toolchains/llvm/prebuilt");
    let preferred = if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "darwin-x86_64"
    } else {
        "linux-x86_64"
    };
    let cand = join(&prebuilt, preferred);
    if Path::new(&join(&cand, "sysroot")).is_dir() {
        return Some(cand);
    }
    let mut entries: Vec<String> = std::fs::read_dir(&prebuilt)
        .ok()?
        .flatten()
        .filter(|e| e.path().join("sysroot").is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    entries.into_iter().next().map(|h| join(&prebuilt, &h))
}

/// Auto-discovers an installed Android NDK root from standard environment variables.
fn discover_android_ndk() -> Option<String> {
    for env_key in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "NDK_HOME"] {
        if let Ok(v) = std::env::var(env_key) {
            let p = normalize(&slashes(&v));
            if !p.is_empty() && resolve_ndk_prebuilt(&p).is_some() {
                return Some(p);
            }
        }
    }
    for sdk_key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(sdk) = std::env::var(sdk_key) {
            let ndk_dir = join(&normalize(&slashes(&sdk)), "ndk");
            let mut vers: Vec<String> = std::fs::read_dir(&ndk_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            vers.sort();
            for v in vers.into_iter().rev() {
                let cand = join(&ndk_dir, &v);
                if resolve_ndk_prebuilt(&cand).is_some() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// The path of a program in the xclang tree, if there is a tree and it has that program.
pub fn tool(name: &str) -> Option<String> {
    which(&format!("{}/bin/{name}", discover_xclang_tree()?))
}

/// Like `tool`, but only if `compiler` is from the xclang tree too: tools of different toolchains don't always fit.
pub fn tool_for(compiler: &str, name: &str) -> Option<String> {
    let tool = tool(name)?;
    (dirname(&which(compiler)?) == dirname(&tool)).then_some(tool)
}

/// Which sanitizers an xclang target has runtime libraries for in `lib/clang/*/lib/<target>`.
pub fn available_sanitizers(c: &Compiler) -> Option<Vec<&'static str>> {
    if !c.xclang() {
        return None;
    }
    let dir = c.runtime_dir()?;
    let arch_suffix = if basename(&dir) == "windows" {
        if c.defines.contains_key("__aarch64__") || c.defines.contains_key("_M_ARM64") {
            Some("-aarch64")
        } else if c.defines.contains_key("__x86_64__") || c.defines.contains_key("_M_X64") {
            Some("-x86_64")
        } else {
            None
        }
    } else {
        None
    };
    let files: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| arch_suffix.is_none_or(|suf| n.contains(suf)))
        .collect();
    let has = |needle: &str| files.iter().any(|f| f.contains(needle));
    let mut out = Vec::new();
    for (name, needle) in [
        ("address", "clang_rt.asan"),
        ("undefined", "clang_rt.ubsan"),
        ("thread", "clang_rt.tsan"),
        ("leak", "clang_rt.lsan"),
        ("memory", "clang_rt.msan"),
        ("fuzzer", "clang_rt.fuzzer"),
    ] {
        if has(needle) {
            out.push(name);
        }
    }
    Some(out)
}

/// Checks requested `b_sanitize` names against the target's available compiler-rt libraries.
pub fn check_sanitizers(c: &Compiler, requested: &[String]) -> Result<(), String> {
    let wanted: Vec<&str> = requested
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none")
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let Some(avail) = available_sanitizers(c) else { return Ok(()) };
    let target = c
        .link_cmd
        .iter()
        .find_map(|a| a.strip_prefix("--target="))
        .unwrap_or(c.host.cpu_family.as_str());
    for name in wanted {
        let base = if name == "fuzzer-no-link" { "fuzzer" } else { name };
        // X9: MemorySanitizer is built from source for xclang Linux glibc targets.
        let is_msan_glibc =
            base == "memory" && target.contains("linux") && !target.contains("musl");
        // Sub-sanitizers like `signed-integer-overflow` or `null` belong to `undefined`.
        let ok = avail.contains(&base)
            || is_msan_glibc
            || !matches!(base, "address" | "undefined" | "thread" | "leak" | "memory" | "fuzzer");
        if !ok {
            let list = if avail.is_empty() { "none".to_string() } else { avail.join(", ") };
            return Err(format!("target `{target}` doesn't have sanitizer `{name}`. It has: {list}"));
        }
    }
    Ok(())
}

/// The targets that a tree has libraries for, which are in a folder with the target's name.
fn targets(tree: &str) -> Vec<String> {
    let names = std::fs::read_dir(tree).into_iter().flatten().flatten().filter(|e| e.path().is_dir());
    let mut names: Vec<String> = names
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.matches('-').count() >= 2)
        .collect();
    names.sort();
    names
}

/// What Rust calls a target of xclang.
fn rust_target(triple: &str) -> String {
    let raw_arch = triple.split('-').next().unwrap_or_default();
    if triple.contains("android") {
        let arch = match raw_arch {
            "arm64" => "aarch64",
            "armv7a" | "armv7" => "armv7",
            a => a,
        };
        let rest = if triple.contains("androideabi") || arch == "armv7" {
            "linux-androideabi"
        } else {
            "linux-android"
        };
        return format!("{arch}-{rest}");
    }
    let arch = raw_arch.replace("arm64", "aarch64");
    let rest = if triple.contains("msvc") {
        "pc-windows-msvc"
    } else if triple.contains("windows") || triple.contains("mingw") {
        "pc-windows-gnullvm"
    } else if triple.contains("apple") {
        "apple-darwin"
    } else if triple.contains("musl") {
        "unknown-linux-musl"
    } else {
        "unknown-linux-gnu"
    };
    format!("{arch}-{rest}")
}

/// Prepares a build for one of xclang's targets (`b_target`), as a cross file would. `native` are the programs from
/// native files, which are for this machine. Others that are already there, as from a profile, go before xclang's.
pub fn apply_target(i: &mut Interp, triple: &str, native: HashMap<String, Vec<String>>) -> Result<(), String> {
    let tree = discover_xclang_tree()
        .ok_or("b_target needs xclang, which is neither in $XCLANG_ROOT, $KAON_LLVM_DIR nor ~/.local/xclang")?;
    // Clang names the files with a target's settings in its own way.
    if !is_file(&format!("{tree}/bin/{}.cfg", triple.replace("-w64-mingw32", "-w64-windows-gnu"))) {
        return Err(format!("xclang doesn't have the target `{triple}`. It has {}", targets(&tree).join(", ")));
    }
    let meta = parse_target(triple);
    let flag = format!("--target={triple}");
    let fetched = |sdk: &str| Path::new(&format!("{tree}/sdk/{sdk}")).is_dir();
    let missing = if meta.system == "darwin" && !cfg!(target_os = "macos") && !fetched("macos") {
        Some(("macos", "Apple's macOS SDK", ""))
    } else if meta.is_msvc && !fetched("windows") {
        // Clang may find those of Visual Studio, but not always.
        let clang = tool("clang").unwrap_or_default();
        let ask = [clang, flag.clone(), "-fsyntax-only".into(), "-x".into(), "c".into(), "-".into()];
        let found = run_readonly(&ask, "", &[], Some("#include <vcruntime.h>\n")).is_ok_and(|o| o.code == 0);
        let other = if cfg!(windows) { ", or use a developer prompt of Visual Studio" } else { "" };
        (!found).then_some(("windows", "Microsoft's libraries and Windows SDK, which Clang doesn't find", other))
    } else {
        None
    };
    if let Some((sdk, what, other)) = missing {
        return Err(format!(
            "`{triple}` needs {what}. If you accept the license, get it with: xclang sdk fetch {sdk} --accept-license{other}"
        ));
    }

    i.binaries.retain(|k, v| native.get(k) != Some(v));
    let ar = if meta.is_msvc { "llvm-lib" } else { "llvm-ar" };
    for (name, program, takes_target) in [
        ("c", "clang", true),
        ("objc", "clang", true),
        ("cpp", "clang++", true),
        ("objcpp", "clang++", true),
        ("windres", "llvm-windres", true),
        ("ar", ar, false),
        ("strip", "llvm-strip", false),
    ] {
        if let Some(p) = tool(program) {
            let cmd = if takes_target { vec![p, flag.clone()] } else { vec![p] };
            i.binaries.entry(name.into()).or_insert(cmd);
        }
    }
    let rustc = native.get("rust").cloned().or_else(|| {
        let v = std::env::var("RUSTC").ok().filter(|v| !v.trim().is_empty())?;
        Some(v.split_whitespace().map(str::to_string).collect())
    });
    let mut rustc = rustc.unwrap_or_else(|| vec!["rustc".into()]);
    rustc.extend(["--target".to_string(), rust_target(triple)]);
    i.binaries.entry("rust".into()).or_insert(rustc);

    i.native_binaries = native;
    i.cross = true;
    i.machine = Rc::new(Machine {
        system: meta.system.into(),
        cpu_family: meta.cpu_family.into(),
        cpu: meta.cpu.into(),
        endian: "little".into(),
    });
    // xclang's musl is only there as a static library.
    if meta.is_musl && !i.opts.given.contains_key("default_library") {
        i.opts.give(HashMap::from([("default_library".to_string(), "static".to_string())]));
    }
    Ok(())
}

/// What rustc needs to link with the libraries of xclang instead of GCC's, or its own.
pub fn rust_link_args(c: &Compiler, target: &str) -> Vec<String> {
    let args: &[&str] = if !c.xclang() {
        &[]
    } else if target.ends_with("-linux-musl") {
        &["-Clink-self-contained=no"]
    } else if target == "x86_64-unknown-linux-gnu" {
        &["-Clink-arg=-l:libunwind.a", "-Clinker-features=-lld"]
    } else if target.ends_with("-linux-gnu") {
        &["-Clink-arg=-l:libunwind.a"]
    } else {
        &[]
    };
    args.iter().map(|a| a.to_string()).collect()
}

/// The same for Microsoft's ABI, where rustc calls the linker itself. xclang's code uses the C runtime as a static
/// library, but the part of it that belongs to Windows as a shared one.
pub fn rust_msvc_link_args(c: &Compiler) -> Vec<String> {
    let Some(linker) = tool_for(&c.link_cmd[0], "lld-link").filter(|_| c.msvc()) else { return vec![] };
    let mut args = vec![format!("-Clinker={linker}"), "-Ctarget-feature=+crt-static".into()];
    let sdk = format!("{}/sdk/windows", dirname(dirname(&linker)));
    if Path::new(&sdk).is_dir() {
        args.push(format!("-Clink-arg=/winsysroot:{sdk}"));
    }
    args.extend(["/nodefaultlib:libucrt.lib", "/defaultlib:ucrt.lib", "/ignore:4099"].map(|a| format!("-Clink-arg={a}")));
    args
}

pub fn toolchain_cmd(args: &[String]) -> Result<u8, String> {
    match args.first().map(String::as_str) {
        Some("xclang") => xclang_generate_cmd(&args[1..]),
        Some("info") => info_cmd(&args[1..]),
        Some("--help" | "-h" | "help") | None => {
            print!("{TOOLCHAIN_USAGE}");
            Ok(0)
        }
        Some(other) => Err(format!("unknown toolchain subcommand `{other}`\n\n{TOOLCHAIN_USAGE}")),
    }
}

fn info_cmd(args: &[String]) -> Result<u8, String> {
    let as_json = args.iter().any(|a| a == "--json");
    let mut summary = toolchain_summary();
    if let Some(tree) = discover_xclang_tree() {
        summary.insert("targets".into(), targets(&tree).join(" "));
        summary.insert("xclang".into(), tree);
    }
    if as_json {
        println!("{:#}", json!(summary));
    } else {
        for (k, v) in summary {
            println!("{k}: {v}");
        }
    }
    Ok(0)
}

fn xclang_generate_cmd(args: &[String]) -> Result<u8, String> {
    let mut tree: Option<String> = None;
    let mut target: Option<String> = None;
    let mut ndk: Option<String> = None;
    let mut sysroot: Option<String> = None;
    let mut android_api: Option<u32> = None;
    let mut out: Option<String> = None;
    let mut inherits: Option<String> = None;
    let mut native = false;
    let mut thinlto = false;
    let mut full_lto = false;
    let mut wpd = false;
    let mut no_exceptions = false;
    let mut no_rtti = false;
    let mut native_arch = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = value_of(args, &mut i, "--tree")? {
            tree = Some(absolute(&v));
        } else if let Some(v) = value_of(args, &mut i, "--target")? {
            target = Some(v);
        } else if let Some(v) = value_of(args, &mut i, "--ndk")? {
            ndk = Some(absolute(&v));
        } else if let Some(v) = value_of(args, &mut i, "--sysroot")? {
            sysroot = Some(absolute(&v));
        } else if let Some(v) = value_of(args, &mut i, "--android-api")? {
            let parsed: u32 = v.parse().map_err(|_| format!("invalid --android-api `{v}` (expected integer, e.g. 29)"))?;
            android_api = Some(parsed);
        } else if let Some(v) = value_of(args, &mut i, "--out")? {
            out = Some(v);
        } else if let Some(v) = value_of(args, &mut i, "-o")? {
            out = Some(v);
        } else if let Some(v) = value_of(args, &mut i, "--inherits")? {
            inherits = Some(v);
        } else if a == "--native" {
            native = true;
        } else if a == "--thinlto" {
            thinlto = true;
        } else if a == "--full-lto" {
            full_lto = true;
        } else if a == "--wpd" {
            wpd = true;
        } else if a == "--no-exceptions" {
            no_exceptions = true;
        } else if a == "--no-rtti" {
            no_rtti = true;
        } else if a == "--native-arch" {
            native_arch = true;
        } else if matches!(a.as_str(), "--help" | "-h") {
            print!("{TOOLCHAIN_USAGE}");
            return Ok(0);
        } else {
            return Err(format!("unknown option `{a}`\n\n{TOOLCHAIN_USAGE}"));
        }
        i += 1;
    }

    let target = target.ok_or_else(|| format!("--target <TRIPLE> is required\n\n{TOOLCHAIN_USAGE}"))?;
    let is_android = parse_target(&target).is_android;
    let ndk_prebuilt = if is_android {
        let root = ndk.or_else(discover_android_ndk);
        root.as_deref().and_then(resolve_ndk_prebuilt)
    } else {
        ndk.as_deref().and_then(resolve_ndk_prebuilt)
    };
    if sysroot.is_none() {
        if let Some(ref prebuilt) = ndk_prebuilt {
            sysroot = Some(join(prebuilt, "sysroot"));
        }
    }
    let tree = match tree {
        Some(t) => t,
        None => {
            if is_android {
                ndk_prebuilt.clone().or_else(discover_xclang_tree).ok_or_else(|| {
                    "could not find Android NDK or xclang tree; pass --ndk <DIR>, --tree <DIR>, or set ANDROID_NDK_HOME / ANDROID_HOME".to_string()
                })?
            } else {
                discover_xclang_tree().ok_or_else(|| {
                    "could not find xclang tree; pass --tree <DIR> or set XCLANG_ROOT".to_string()
                })?
            }
        }
    };

    let cfg = XclangConfig {
        tree,
        target,
        sysroot,
        android_api,
        inherits,
        native,
        thinlto,
        full_lto,
        wpd,
        no_exceptions,
        no_rtti,
        native_arch,
        host_exe: if cfg!(windows) { ".exe" } else { "" },
    };
    let content = render_machine_file(&cfg);

    if let Some(out_path) = out {
        let abs = absolute(&out_path);
        let parent = dirname(&abs);
        if !parent.is_empty() {
            mkdir(parent)?;
        }
        std::fs::write(&abs, &content).map_err(|e| format!("can't write {out_path}: {e}"))?;
        let kind = if cfg.inherits.is_some() {
            "profile"
        } else if cfg.native {
            "native"
        } else {
            "cross"
        };
        println!("Wrote Kaon {kind} file to {out_path}");
    } else {
        print!("{content}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_targets_for_rust() {
        for (ours, rust) in [
            ("aarch64-w64-mingw32", "aarch64-pc-windows-gnullvm"),
            ("x86_64-pc-linux-gnu", "x86_64-unknown-linux-gnu"),
            ("arm64-apple-macos", "aarch64-apple-darwin"),
            ("x86_64-unknown-linux-musl", "x86_64-unknown-linux-musl"),
            ("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc"),
            ("aarch64-linux-android29", "aarch64-linux-android"),
            ("armv7a-linux-androideabi29", "armv7-linux-androideabi"),
            ("x86_64-linux-android29", "x86_64-linux-android"),
            ("i686-linux-android29", "i686-linux-android"),
        ] {
            assert_eq!(rust_target(ours), rust);
        }
    }

    #[test]
    fn renders_android_ndk_cross_file() {
        let ini = render_machine_file(&XclangConfig {
            tree: "C:/Android/ndk/30.0.16248370/toolchains/llvm/prebuilt/windows-x86_64".into(),
            target: "aarch64-linux-android".into(),
            sysroot: Some("C:/Android/ndk/30.0.16248370/toolchains/llvm/prebuilt/windows-x86_64/sysroot".into()),
            android_api: Some(29),
            thinlto: true,
            host_exe: ".exe",
            ..Default::default()
        });
        assert!(ini.contains("--target=aarch64-linux-android29"));
        assert!(ini.contains("--sysroot=C:/Android/ndk/30.0.16248370/toolchains/llvm/prebuilt/windows-x86_64/sysroot"));
        assert!(ini.contains("'-fPIC'"));
        assert!(ini.contains("'-fuse-ld=lld'"));
        assert!(ini.contains("'-Wl,--call-graph-profile-sort=cdsort'"));
        assert!(ini.contains("'-Wl,--icf=safe', '-Wl,--gc-sections'"));
        assert!(ini.contains("[properties]\nneeds_exe_wrapper = true\nsys_root = 'C:/Android/ndk/30.0.16248370/toolchains/llvm/prebuilt/windows-x86_64/sysroot'"));
        assert!(ini.contains("[host_machine]\nsystem = 'android'\ncpu_family = 'aarch64'\ncpu = 'aarch64'\nendian = 'little'\n"));
        assert_eq!(normalize_android_triple("aarch64-linux-android24", None), "aarch64-linux-android24");
        assert_eq!(normalize_android_triple("aarch64-linux-android", None), "aarch64-linux-android29");
    }

    #[test]
    fn renders_native_mingw_profile() {
        let ini = render_machine_file(&XclangConfig {
            tree: "C:/xclang".into(),
            target: "x86_64-w64-mingw32".into(),
            inherits: Some("release".into()),
            native: true,
            thinlto: true,
            native_arch: true,
            host_exe: ".exe",
            ..Default::default()
        });
        assert!(ini.contains("[profile]\ninherits = 'release'\n"));
        assert!(ini.contains("c = 'C:/xclang/bin/clang.exe'"));
        assert!(ini.contains("cpp = 'C:/xclang/bin/clang++.exe'"));
        assert!(ini.contains("ar = 'C:/xclang/bin/llvm-ar.exe'"));
        assert!(ini.contains("clang-scan-deps = 'C:/xclang/bin/clang-scan-deps.exe'"));
        assert!(ini.contains("windres = 'C:/xclang/bin/llvm-windres.exe'"));
        assert!(ini.contains("'-march=native', '-flto=thin', '-fno-split-lto-unit'"));
        assert!(ini.contains("'-Wl,--lto-O3', '-Wl,--lto-CGO3'"));
        assert!(ini.contains("'-Wl,-mllvm,-enable-ext-tsp-block-placement=true'"));
        assert!(ini.contains("'-Wl,-mllvm,-hot-cold-split=true'"));
        assert!(ini.contains("'-Wl,-mllvm,-import-instr-limit=150'"));
        assert!(ini.contains("'-Wl,--thinlto-jobs=all', '-Wl,--threads=all'"));
        assert!(!ini.contains("--call-graph-profile-sort=cdsort"));
        assert!(ini.contains("'-Wl,--icf=safe', '-Wl,--gc-sections'"));
        assert!(!ini.contains("[host_machine]"));
    }

    #[test]
    fn renders_full_lto_and_wpd_linux() {
        let ini = render_machine_file(&XclangConfig {
            tree: "/opt/xclang".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            full_lto: true,
            wpd: true,
            host_exe: "",
            ..Default::default()
        });
        assert!(ini.contains("'-flto=full'"));
        assert!(ini.contains("'-fsplit-lto-unit', '-fwhole-program-vtables', '-fvisibility=hidden', '-fvisibility-inlines-hidden'"));
        assert!(!ini.contains("-fno-split-lto-unit"));
        assert!(ini.contains("'-Wl,--lto-O3', '-Wl,--lto-CGO3'"));
        assert!(ini.contains("'-Wl,--lto-partitions=8'"));
        assert!(ini.contains("'-Wl,--call-graph-profile-sort=cdsort'"));
        assert!(!ini.contains("--thinlto-jobs=all"));
    }

    #[test]
    fn renders_cross_musl_static() {
        let ini = render_machine_file(&XclangConfig {
            tree: "/opt/xclang".into(),
            target: "aarch64-unknown-linux-musl".into(),
            no_exceptions: true,
            no_rtti: true,
            host_exe: "",
            ..Default::default()
        });
        assert!(ini.contains("c = '/opt/xclang/bin/clang'"));
        assert!(ini.contains("'-fno-exceptions', '-fno-rtti'"));
        assert!(ini.contains("'-static'"));
        assert!(!ini.contains("windres"));
        assert!(ini.contains("[host_machine]\nsystem = 'linux'\ncpu_family = 'aarch64'\ncpu = 'aarch64'\nendian = 'little'\n"));
    }

    #[test]
    fn renders_msvc_and_darwin_rules() {
        let msvc = render_machine_file(&XclangConfig {
            tree: "C:/xclang".into(),
            target: "x86_64-pc-windows-msvc".into(),
            thinlto: true,
            host_exe: ".exe",
            ..Default::default()
        });
        assert!(msvc.contains("ar = 'C:/xclang/bin/llvm-lib.exe'"));
        assert!(msvc.contains("system = 'windows'"));
        assert!(!msvc.contains("--lto-O3"));

        let darwin = render_machine_file(&XclangConfig {
            tree: "/opt/xclang".into(),
            target: "aarch64-apple-darwin".into(),
            thinlto: true,
            host_exe: "",
            ..Default::default()
        });
        assert!(!darwin.contains("--icf=safe"));
        assert!(!darwin.contains("--thinlto-jobs=all"));
        assert!(darwin.contains("'-Wl,--lto-O3', '-Wl,--lto-CGO3'"));
        assert!(darwin.contains("system = 'darwin'"));
    }
}
