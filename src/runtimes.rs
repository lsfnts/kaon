//! Building xclang's C++ runtime libraries (`b_runtimes=source`) and MemorySanitizer
//! (`b_sanitize=memory`) from xclang's bundled source tree using CMake.

use crate::toolchain::Compiler;
use crate::util::*;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct RuntimeSpec {
    pub tree: String,
    pub target: String,
    pub system: String,
    pub cpu_family: String,
    pub stamp: String,
    pub hardening: String,
    pub abi_unstable: bool,
    pub exceptions: bool,
    pub rtti: bool,
    pub msan: bool,
}

#[derive(Clone, Debug)]
pub struct BuiltRuntime {
    pub include_dirs: Vec<String>,
    pub libcxx: String,
    pub libunwind: Option<String>,
    pub modules_manifest: Option<String>,
    pub msan_libs: Vec<String>,
}

impl RuntimeSpec {
    pub fn cache_key(&self) -> String {
        let desc = format!(
            "target={} hardening={} abi={} eh={} rtti={} msan={} stamp={}",
            self.target,
            self.hardening,
            if self.abi_unstable { "unstable" } else { "default" },
            self.exceptions,
            self.rtti,
            self.msan,
            self.stamp
        );
        sha1(&desc)[..16].to_string()
    }

    pub fn cache_dir(&self) -> Result<String, String> {
        let base = if WINDOWS {
            std::env::var("LOCALAPPDATA").ok()
        } else {
            std::env::var("XDG_CACHE_HOME")
                .ok()
                .or_else(|| std::env::var("HOME").ok().map(|h| format!("{h}/.cache")))
        }
        .ok_or("can't determine user cache directory for b_runtimes=source")?;
        let slug = format!(
            "{}-{}-{}",
            self.target,
            if self.msan { "msan" } else { &self.hardening },
            self.cache_key()
        );
        Ok(normalize(&format!("{}/kaon/runtimes/{slug}", slashes(&base))))
    }
}

pub fn target_of(c: &Compiler) -> String {
    if let Some(t) = c.link_cmd.iter().find_map(|a| a.strip_prefix("--target=")) {
        return t.to_string();
    }
    let cmd = [c.link_cmd[0].clone(), "-dumpmachine".into()];
    if let Ok(o) = run_readonly(&cmd, "", &[], None)
        && o.code == 0
    {
        let t = o.out.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    format!("{}-unknown-{}", c.host.cpu_family, c.host.system)
}

fn find_file_recursive(dir: &str, wanted: &str) -> Option<String> {
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file() && p.file_name().is_some_and(|n| n == wanted) {
            return Some(normalize(&slashes(&p.to_string_lossy())));
        } else if p.is_dir()
            && let Some(found) = find_file_recursive(&p.to_string_lossy(), wanted)
        {
            return Some(found);
        }
    }
    None
}

fn load_built(root: &str, target: &str, msan: bool) -> Option<BuiltRuntime> {
    let libcxx = join(root, "lib/libc++.a");
    let inc_common = join(root, "include/c++/v1");
    if !Path::new(&libcxx).is_file() || !Path::new(&inc_common).is_dir() {
        return None;
    }
    let mut include_dirs = Vec::new();
    let inc_target = join(root, &format!("include/{target}/c++/v1"));
    if Path::new(&inc_target).is_dir() {
        include_dirs.push(normalize(&inc_target));
    }
    include_dirs.push(normalize(&inc_common));

    let libunwind = if msan {
        None
    } else {
        Some(normalize(&join(root, "lib/libunwind.a"))).filter(|p| Path::new(p).is_file())
    };
    let modules_manifest = Some(normalize(&join(root, "lib/libc++.modules.json"))).filter(|p| Path::new(p).is_file());

    let mut msan_libs = Vec::new();
    if msan {
        let rt_root = join(root, "msan");
        let msan_a = find_file_recursive(&rt_root, "libclang_rt.msan.a")
            .or_else(|| find_file_recursive(&rt_root, "libclang_rt.msan-x86_64.a"))
            .or_else(|| find_file_recursive(&rt_root, "libclang_rt.msan-aarch64.a"))?;
        msan_libs.push(msan_a);
        if let Some(cxx_a) = find_file_recursive(&rt_root, "libclang_rt.msan_cxx.a")
            .or_else(|| find_file_recursive(&rt_root, "libclang_rt.msan_cxx-x86_64.a"))
            .or_else(|| find_file_recursive(&rt_root, "libclang_rt.msan_cxx-aarch64.a"))
        {
            msan_libs.push(cxx_a);
        }
    }

    Some(BuiltRuntime {
        include_dirs,
        libcxx: normalize(&libcxx),
        libunwind,
        modules_manifest,
        msan_libs,
    })
}

fn cmake_system_name(system: &str) -> &'static str {
    match system {
        "windows" => "Windows",
        "darwin" => "Darwin",
        _ => "Linux",
    }
}

fn run_checked(cmd: &mut Command, what: &str) -> Result<(), String> {
    let out = cmd.output().map_err(|e| format!("{what}: failed to launch: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!("{what} failed:\n{stdout}{stderr}"));
    }
    Ok(())
}

/// Ensures the requested runtime variant is built in the user's cache and returns its paths.
/// Builds in a private temp directory and atomically renames into place so parallel builds never collide.
pub fn ensure_runtime(spec: &RuntimeSpec) -> Result<BuiltRuntime, String> {
    let dest = spec.cache_dir()?;
    if let Some(r) = load_built(&dest, &spec.target, spec.msan) {
        return Ok(r);
    }

    let cmake = which("cmake").ok_or("b_runtimes=source needs CMake in PATH")?;
    let _python = which("python3")
        .or_else(|| which("python"))
        .ok_or("b_runtimes=source needs Python in PATH")?;
    let generator = if which("ninja").is_some() { Some("Ninja") } else { None };

    let src = normalize(&join(&spec.tree, "libc++/src/runtimes"));
    let cxx_cache = normalize(&join(&spec.tree, "lib/cmake/xclang/runtimes-cxx.cmake"));
    let rt_cache = normalize(&join(&spec.tree, "lib/cmake/xclang/runtimes-compiler-rt.cmake"));
    if !is_dir(&src) || !is_file(&cxx_cache) {
        return Err(format!("xclang tree `{}` doesn't have libc++/src/runtimes and runtimes-cxx.cmake", spec.tree));
    }

    let bin = |name: &str| {
        let exe = if WINDOWS { format!("{name}.exe") } else { name.to_string() };
        normalize(&join(&spec.tree, &format!("bin/{exe}")))
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = format!("{dest}.tmp.{}.{seq}", std::process::id());
    let build_cxx = format!("{stage}/build-cxx");
    let install = format!("{stage}/install");
    let _ = std::fs::remove_dir_all(&stage);
    mkdir(&build_cxx)?;
    mkdir(&install)?;

    let cleanup = |stage: &str| {
        let _ = std::fs::remove_dir_all(stage);
    };

    println!(
        "Building C++ runtime from source for {} (hardening={}, abi={}, eh={}, rtti={}, msan={})...",
        spec.target,
        spec.hardening,
        if spec.abi_unstable { "unstable" } else { "default" },
        spec.exceptions,
        spec.rtti,
        spec.msan
    );

    let on_off = |b: bool| if b { "ON" } else { "OFF" };
    let mut cfg = Command::new(&cmake);
    cfg.arg("-S").arg(&src).arg("-B").arg(&build_cxx).arg("-C").arg(&cxx_cache);
    if let Some(g) = generator {
        cfg.arg("-G").arg(g);
    }
    cfg.arg(format!("-DCMAKE_SYSTEM_NAME={}", cmake_system_name(&spec.system)))
        .arg(format!("-DCMAKE_SYSTEM_PROCESSOR={}", spec.cpu_family))
        .arg(format!("-DCMAKE_C_COMPILER={}", bin("clang")))
        .arg(format!("-DCMAKE_CXX_COMPILER={}", bin("clang++")))
        .arg(format!("-DCMAKE_AR={}", bin("llvm-ar")))
        .arg(format!("-DCMAKE_RANLIB={}", bin("llvm-ranlib")))
        .arg(format!("-DCMAKE_NM={}", bin("llvm-nm")))
        .arg(format!("-DCMAKE_STRIP={}", bin("llvm-strip")))
        .arg(format!("-DCMAKE_C_COMPILER_TARGET={}", spec.target))
        .arg(format!("-DCMAKE_CXX_COMPILER_TARGET={}", spec.target))
        .arg(format!("-DCMAKE_ASM_COMPILER_TARGET={}", spec.target))
        .arg("-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY")
        .arg(if spec.msan {
            "-DLLVM_ENABLE_RUNTIMES=libcxx;libcxxabi"
        } else {
            "-DLLVM_ENABLE_RUNTIMES=libcxx;libcxxabi;libunwind"
        })
        .arg("-DLLVM_INCLUDE_DOCS=OFF")
        .arg("-DLIBCXX_INCLUDE_DOCS=OFF")
        .arg("-DLIBUNWIND_INCLUDE_DOCS=OFF")
        .arg(format!("-DCMAKE_INSTALL_PREFIX={install}"))
        .arg(format!("-DLIBCXX_HARDENING_MODE={}", spec.hardening))
        .arg(format!("-DLIBCXX_ENABLE_EXCEPTIONS={}", on_off(spec.exceptions)))
        .arg(format!("-DLIBCXX_ENABLE_RTTI={}", on_off(spec.rtti)))
        .arg(format!("-DLIBCXXABI_ENABLE_EXCEPTIONS={}", on_off(spec.exceptions)))
        .arg(format!("-DLIBCXX_ABI_UNSTABLE={}", on_off(spec.abi_unstable)));
    if spec.msan {
        cfg.arg("-DLLVM_USE_SANITIZER=MemoryWithOrigins");
    }

    if let Err(e) = run_checked(&mut cfg, "CMake configure (runtimes-cxx)") {
        cleanup(&stage);
        return Err(e);
    }
    let mut bld = Command::new(&cmake);
    bld.args(["--build", &build_cxx, "--parallel"]);
    if let Err(e) = run_checked(&mut bld, "CMake build (runtimes-cxx)") {
        cleanup(&stage);
        return Err(e);
    }
    let mut inst = Command::new(&cmake);
    inst.args(["--install", &build_cxx]);
    if let Err(e) = run_checked(&mut inst, "CMake install (runtimes-cxx)") {
        cleanup(&stage);
        return Err(e);
    }

    if spec.msan {
        let build_rt = format!("{stage}/build-rt");
        let msan_inst = format!("{install}/msan");
        mkdir(&build_rt)?;
        mkdir(&msan_inst)?;
        let mut rcfg = Command::new(&cmake);
        rcfg.arg("-S").arg(&src).arg("-B").arg(&build_rt).arg("-C").arg(&rt_cache);
        if let Some(g) = generator {
            rcfg.arg("-G").arg(g);
        }
        rcfg.arg(format!("-DCMAKE_SYSTEM_NAME={}", cmake_system_name(&spec.system)))
            .arg(format!("-DCMAKE_SYSTEM_PROCESSOR={}", spec.cpu_family))
            .arg(format!("-DCMAKE_C_COMPILER={}", bin("clang")))
            .arg(format!("-DCMAKE_CXX_COMPILER={}", bin("clang++")))
            .arg(format!("-DCMAKE_AR={}", bin("llvm-ar")))
            .arg(format!("-DCMAKE_RANLIB={}", bin("llvm-ranlib")))
            .arg(format!("-DCMAKE_NM={}", bin("llvm-nm")))
            .arg(format!("-DCMAKE_STRIP={}", bin("llvm-strip")))
            .arg(format!("-DCMAKE_C_COMPILER_TARGET={}", spec.target))
            .arg(format!("-DCMAKE_CXX_COMPILER_TARGET={}", spec.target))
            .arg(format!("-DCMAKE_ASM_COMPILER_TARGET={}", spec.target))
            .arg("-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY")
            .arg(format!("-DCMAKE_INSTALL_PREFIX={msan_inst}"))
            .arg("-DCOMPILER_RT_BUILD_PROFILE=OFF")
            .arg("-DCOMPILER_RT_BUILD_SANITIZERS=ON")
            .arg("-DCOMPILER_RT_SANITIZERS_TO_BUILD=msan");
        if let Err(e) = run_checked(&mut rcfg, "CMake configure (runtimes-compiler-rt)") {
            cleanup(&stage);
            return Err(e);
        }
        let mut rbld = Command::new(&cmake);
        let msan_target = format!("clang_rt.msan-{}", spec.cpu_family);
        let msan_cxx_target = format!("clang_rt.msan_cxx-{}", spec.cpu_family);
        rbld.args(["--build", &build_rt, "--target", &msan_target, &msan_cxx_target, "--parallel"]);
        if let Err(e) = run_checked(&mut rbld, "CMake build (runtimes-compiler-rt)") {
            cleanup(&stage);
            return Err(e);
        }
        // Copy only the built static MSan archives (avoids unrelated dynamic symbol lists).
        for (want, dst_name) in [
            (format!("lib{msan_target}.a"), "libclang_rt.msan.a"),
            (format!("lib{msan_cxx_target}.a"), "libclang_rt.msan_cxx.a"),
            ("libclang_rt.msan.a".to_string(), "libclang_rt.msan.a"),
            ("libclang_rt.msan_cxx.a".to_string(), "libclang_rt.msan_cxx.a"),
        ] {
            if let Some(found) = find_file_recursive(&build_rt, &want) {
                let dst = join(&msan_inst, dst_name);
                if let Err(e) = std::fs::copy(&found, &dst) {
                    cleanup(&stage);
                    return Err(format!("can't copy {found} to {dst}: {e}"));
                }
            }
        }
    }

    mkdir(dirname(&dest))?;
    if Path::new(&dest).exists() {
        // Another concurrent build may have finished first.
        cleanup(&stage);
        return load_built(&dest, &spec.target, spec.msan)
            .ok_or_else(|| format!("cached runtime at {dest} is incomplete"));
    }
    if let Err(e) = std::fs::rename(&install, &dest) {
        cleanup(&stage);
        if let Some(r) = load_built(&dest, &spec.target, spec.msan) {
            return Ok(r);
        }
        return Err(format!("can't move built runtime to {dest}: {e}"));
    }
    cleanup(&stage);
    load_built(&dest, &spec.target, spec.msan)
        .ok_or_else(|| format!("built runtime at {dest} is missing expected libraries"))
}
