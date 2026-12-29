//! Runs Kaon on whole projects. Those that compile need Clang in `PATH`, and are skipped without it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Project {
    dir: PathBuf,
}

fn clear_readonly(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    clear_readonly(&entry.path());
                }
            }
        }
    }
}

impl Project {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let mut dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if dir.exists() {
            clear_readonly(&dir);
            // Windows doesn't remove a folder that another program has open, such as one that watches git repositories.
            // What is left of an earlier run would then get into this one.
            if std::fs::remove_dir_all(&dir).is_err() && dir.exists() {
                dir.set_file_name(format!("{name} {}", std::process::id()));
            }
        }
        let p = Project { dir };
        for (f, text) in files {
            p.write(f, text);
        }
        p
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"))
    }

    fn kaon(&self, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
        kaon(&self.dir, args, env)
    }

    fn ok(&self, args: &[&str]) -> String {
        self.ok_env(args, &[])
    }

    fn ok_env(&self, args: &[&str], env: &[(&str, &str)]) -> String {
        let (ok, out) = self.kaon(args, env);
        assert!(ok, "kaon {args:?} failed:\n{out}");
        out
    }
}

fn kaon(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kaon"));
    c.args(args)
        .current_dir(dir)
        .env("CC", "clang")
        .env("CXX", "clang++")
        .env("NO_COLOR", "1")
        .env("KAON_AGENT", "0");
    let o = c.envs(env.iter().copied()).output().unwrap();
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
}

fn has(program: &str) -> bool {
    Command::new(program).arg("--version").output().is_ok_and(|o| o.status.success())
}

fn can_build() -> bool {
    let ok = has("clang") && has("clang++");
    if !ok {
        eprintln!("skipped: needs clang");
    }
    ok
}

#[test]
fn xclang_by_default() {
    if !can_build() {
        return;
    }
    // Any Clang does as the tree: what matters is that it is used by its path, and not as a name from PATH.
    let exe = |n: &str| format!("{n}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap();
    let Some(bin) = std::env::split_paths(&path)
        .find(|d| d.ends_with("bin") && d.join(exe("clang")).is_file() && d.join(exe("clang++")).is_file())
    else {
        eprintln!("skipped: clang isn't in a folder named bin");
        return;
    };
    let root = bin.parent().unwrap().to_str().unwrap();
    let p = Project::new(
        "xclang_by_default",
        &[
            (
                "kaon.build",
                "project('x', 'c', 'cpp')\nl = static_library('l', 'l.c')\ntest('t', executable('app', 'main.cpp', link_with: l))\n",
            ),
            ("l.c", "int l(void) { return 0; }\n"),
            ("main.cpp", "extern \"C\" int l(void);\nint main() { return l(); }\n"),
        ],
    );
    let dir = bin.to_str().unwrap().replace('\\', "/");
    let out = p.ok_env(&["setup", "build"], &[("XCLANG_ROOT", root), ("CC", ""), ("CXX", "")]);
    assert!(out.contains(&format!("C compiler: {dir}/clang")), "{out}");
    assert!(out.contains(&format!("C++ compiler: {dir}/clang++")), "{out}");
    p.ok_env(&["test", "-C", "build"], &[("XCLANG_ROOT", root), ("CC", ""), ("CXX", "")]);

    // The environment goes first.
    let out = p.ok_env(&["setup", "given"], &[("XCLANG_ROOT", root)]);
    assert!(out.contains("C compiler: clang (") && out.contains("C++ compiler: clang++ ("), "{out}");

    // If the tree has no compiler, there are the usual names.
    let empty = p.dir.join("empty");
    std::fs::create_dir_all(empty.join("bin")).unwrap();
    let env = [("XCLANG_ROOT", empty.to_str().unwrap()), ("CC", ""), ("CXX", "")];
    let out = p.ok_env(&["setup", "usual"], &env);
    assert!(out.contains("C compiler: ") && !out.contains(&format!("compiler: {dir}/")), "{out}");
}

/// Whether there is an xclang, with the libraries of all its targets.
fn has_xclang() -> bool {
    let ok = kaon(Path::new("."), &["toolchain", "info"], &[]).1.contains("x86_64-unknown-linux-musl");
    if !ok {
        eprintln!("skipped: needs xclang");
    }
    ok
}

#[test]
fn import_std() {
    if !can_build() || !has_xclang() {
        return;
    }
    let p = Project::new(
        "import_std",
        &[
            (
                "kaon.build",
                "project('s', 'cpp', default_options: ['cpp_std=c++23'])\na = static_library('a', 'a.cpp', cpp_args: '-DA=1')\n\
                 test('t', executable('app', 'main.cpp', 'm.cppm', link_with: a))\n",
            ),
            ("a.cpp", "import std.compat;\nstd::string a() { return std::format(\"{}\", strlen(\"abc\") + A); }\n"),
            ("m.cppm", "export module m;\nimport std;\nexport std::string m() { return \"m\"; }\n"),
            (
                "main.cpp",
                "import std;\nimport m;\nstd::string a();\nint main() { std::println(\"said {}{}\", m(), a()); }\n",
            ),
        ],
    );
    p.ok(&["setup", "build"]);
    // Both targets use the same module, as only their own defines are different.
    assert_eq!(std::fs::read_dir(p.dir.join("build/kaon-std")).unwrap().count(), 2);
    let out = p.ok(&["test", "-C", "build", "-v"]);
    assert!(out.contains("said m4"), "{out}");
    assert!(p.ok(&["compile", "-C", "build"]).contains("no work to do"));
}

#[test]
fn xclang_target() {
    if !can_build() || !has_xclang() {
        return;
    }
    let p = Project::new(
        "xclang_target",
        &[
            (
                "kaon.build",
                "project('t', 'c')\nassert(meson.is_cross_build() and host_machine.system() == 'linux')\n\
                 assert(host_machine.cpu_family() == 'aarch64')\n\
                 executable('app', 'main.c', link_with: library('l', 'l.c'))\n",
            ),
            ("main.c", "int l(void);\nint main(void) { return l(); }\n"),
            ("l.c", "int l(void) { return 0; }\n"),
        ],
    );
    let options = ["-Db_target=aarch64-unknown-linux-musl", "-Db_lto=true", "-Db_symbols=true"];
    // What is meant for this machine must not get into a build for another one.
    p.ok_env(&[&["setup", "build"], &options[..]].concat(), &[("CFLAGS", "--no-such-argument")]);
    p.ok(&["compile", "-C", "build"]);
    let elf = std::fs::read(p.dir.join("build/app")).unwrap();
    assert!(elf.starts_with(b"\x7fELF") && elf[18] == 0xb7, "not for ARM64");
    assert!(p.dir.join("build/app.gsym").exists());
    assert!(p.dir.join("build/libl.a").exists());
    assert!(p.dir.join("build/kaon-private/thinlto").exists());

    let (ok, out) = p.kaon(&["setup", "other", "-Db_target=mips-none-elf"], &[]);
    assert!(!ok && out.contains("doesn't have the target `mips-none-elf`"), "{out}");
}

#[test]
fn stdlib_platform() {
    if !can_build() || !has_xclang() {
        return;
    }
    let p = Project::new(
        "stdlib_platform",
        &[
            (
                "kaon.build",
                "project('sp', 'cpp', default_options: ['cpp_std=c++23'])\nexecutable('app', 'main.cpp')\n",
            ),
            ("main.cpp", "import std;\nint main() { std::println(\"hi\"); }\n"),
        ],
    );
    // On MinGW with -stdlib=platform, xclang's libc++ modules are not used, so import std gives a clear error.
    let (ok, out) = p.kaon(&["setup", "build", "-Db_stdlib=platform"], &[]);
    assert!(
        !ok && out.contains("has no modules that Kaon knows"),
        "expected clear error for import std with -stdlib=platform, got: {out}"
    );
}

#[test]
fn unavailable_sanitizers() {
    if !can_build() || !has_xclang() {
        return;
    }
    let p = Project::new(
        "unavailable_sanitizers",
        &[
            ("kaon.build", "project('san', 'c')\nexecutable('app', 'main.c')\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    let (ok, out) = p.kaon(&["setup", "build", "-Db_target=x86_64-w64-mingw32", "-Db_sanitize=thread"], &[]);
    assert!(!ok, "expected error for thread sanitizer on MinGW, got: {out}");
    assert!(
        out.contains("doesn't have sanitizer `thread`") && out.contains("address") && out.contains("undefined"),
        "unexpected error: {out}"
    );
}

#[test]
fn first_import_std_reconfigures() {
    if !can_build() || !has_xclang() {
        return;
    }
    let p = Project::new(
        "first_import_std_reconfigures",
        &[
            (
                "kaon.build",
                "project('s', 'cpp', default_options: ['cpp_std=c++23'])\ntest('t', executable('app', 'main.cpp'))\n",
            ),
            ("main.cpp", "#include <stdio.h>\nint main() { puts(\"plain\"); }\n"),
        ],
    );
    p.ok(&["setup", "build"]);
    p.ok(&["compile", "-C", "build"]);
    // An ordinary edit must NOT reconfigure.
    std::thread::sleep(std::time::Duration::from_millis(20));
    p.write("main.cpp", "#include <stdio.h>\nint main() { puts(\"edited\"); }\n");
    let out = p.ok(&["compile", "-C", "build"]);
    assert!(!out.contains("Configuring again"), "ordinary edit reconfigured: {out}");
    // Adding the first `import std;` must reconfigure and build cleanly.
    std::thread::sleep(std::time::Duration::from_millis(20));
    p.write("main.cpp", "import std;\nint main() { std::println(\"now_std\"); }\n");
    let out = p.ok(&["compile", "-C", "build"]);
    assert!(out.contains("Configuring again"), "expected reconfigure on first import std: {out}");
    let out = p.ok(&["test", "-C", "build", "-v"]);
    assert!(out.contains("now_std"), "{out}");
}

#[test]
fn sanitizers_ubsan_tsan_lsan() {
    if !can_build() || !has_xclang() {
        return;
    }
    // 1. UBSan on Windows (MinGW x64)
    let p = Project::new(
        "sanitizers_ubsan",
        &[
            ("kaon.build", "project('ub', 'c')\nexecutable('app', 'main.c')\n"),
            ("main.c", "#include <limits.h>\nint add(int a, int b) { return a + b; }\nint main(void) { volatile int x = INT_MAX; return add(x, 1) > 0 ? 0 : 1; }\n"),
        ],
    );
    p.ok(&["setup", "build", "-Db_sanitize=undefined"]);
    p.ok(&["compile", "-C", "build"]);
    let exe = p.dir.join(format!("build/app{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(&exe).output().unwrap();
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(combined.contains("runtime error"), "expected UBSan error, got: {combined}");

    // 2. TSan and LSan in WSL (x86_64-unknown-linux-gnu)
    if !has_wsl() {
        return;
    }
    let pt = Project::new(
        "sanitizers_tsan",
        &[
            ("kaon.build", "project('ts', 'c')\nexecutable('app', 'main.c', link_args: ['-lpthread'])\n"),
            ("main.c", "#include <pthread.h>\nint shared = 0;\nvoid *f(void *p) { (void)p; shared++; return 0; }\nint main(void) { pthread_t t; pthread_create(&t, 0, f, 0); shared++; pthread_join(t, 0); return 0; }\n"),
        ],
    );
    pt.ok(&["setup", "build", "-Db_target=x86_64-unknown-linux-gnu", "-Db_sanitize=thread"]);
    pt.ok(&["compile", "-C", "build"]);
    let out = run_in_wsl(&pt.dir.join("build/app"), &[]);
    assert!(out.contains("ThreadSanitizer: data race"), "expected TSan error, got: {out}");

    let pl = Project::new(
        "sanitizers_lsan",
        &[
            ("kaon.build", "project('ls', 'c')\nexecutable('app', 'main.c')\n"),
            ("main.c", "#include <stdlib.h>\nvoid *leak(void) { return malloc(64); }\nint main(void) { return leak() != 0 ? 0 : 1; }\n"),
        ],
    );
    pl.ok(&["setup", "build", "-Db_target=x86_64-unknown-linux-gnu", "-Db_sanitize=leak"]);
    pl.ok(&["compile", "-C", "build"]);
    let out = run_in_wsl(&pl.dir.join("build/app"), &[]);
    assert!(out.contains("detected memory leaks"), "expected LSan error, got: {out}");
}

#[test]
fn libfuzzer_finds_bug() {
    if !can_build() || !has_xclang() || !has_wsl() {
        return;
    }
    let p = Project::new(
        "libfuzzer_finds_bug",
        &[
            (
                "kaon.build",
                "project('fuzz', 'cpp')\n\
                 executable('fuzz', 'fuzz.cpp', cpp_args: ['-fsanitize=fuzzer-no-link'], link_args: ['-fsanitize=fuzzer'])\n",
            ),
            (
                "fuzz.cpp",
                "#include <cstdint>\n#include <cstddef>\n\
                 extern \"C\" int LLVMFuzzerTestOneInput(const uint8_t *data, size_t size) {\n\
                   if (size >= 3 && data[0] == 'B' && data[1] == 'U' && data[2] == 'G') __builtin_trap();\n\
                   return 0;\n\
                 }\n",
            ),
        ],
    );
    p.ok(&["setup", "build", "-Db_target=x86_64-unknown-linux-gnu"]);
    p.ok(&["compile", "-C", "build"]);
    let out = run_in_wsl(&p.dir.join("build/fuzz"), &["-runs=50000"]);
    assert!(out.contains("ERROR: libFuzzer"), "expected libFuzzer to find bug, got: {out}");
}

fn has_wsl() -> bool {
    let ok = std::process::Command::new("wsl")
        .args(["true"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipped: needs WSL");
    }
    ok
}

fn run_in_wsl(exe: &Path, args: &[&str]) -> String {
    let win = exe.to_string_lossy().replace('\\', "/");
    let wsl_path = if let Some((drive, rest)) = win.split_once(':') {
        format!("/mnt/{}{}", drive.to_ascii_lowercase(), rest)
    } else {
        win
    };
    let mut cmd = std::process::Command::new("wsl");
    cmd.arg(&wsl_path).args(args);
    let out = cmd.output().unwrap();
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn pgo_generate_use_and_auto() {
    if !can_build() || !has_xclang() {
        return;
    }
    let p = Project::new(
        "pgo_generate_use_and_auto",
        &[
            (
                "kaon.build",
                "project('pgo', 'c', default_options: ['buildtype=release'])\n\
                 app = executable('app', 'main.c')\n\
                 test('run', app)\n",
            ),
            (
                "main.c",
                "__attribute__((noinline)) static int hot_static(int n) {\n\
                   int s = 0;\n\
                   for (int i = 0; i < n; i++) s += i;\n\
                   return s;\n\
                 }\n\
                 int main(void) { return hot_static(1000) > 0 ? 0 : 1; }\n",
            ),
        ],
    );
    let pgo_dir = p.dir.join("profiles");
    let pgo_arg = format!("-Db_pgo_dir={}", pgo_dir.to_string_lossy().replace('\\', "/"));

    // 1. `use` with no profiles fails clearly.
    let (ok, out) = p.kaon(&["setup", "use_empty", "-Db_pgo=use", &pgo_arg], &[]);
    assert!(!ok && out.contains("no PGO profiles"), "expected missing profiles error, got: {out}");

    // 2. `generate` -> run -> `use`
    p.ok(&["setup", "gen", "-Db_pgo=generate", &pgo_arg]);
    p.ok(&["compile", "-C", "gen"]);
    p.ok(&["test", "-C", "gen", "--no-rebuild"]);
    assert!(
        std::fs::read_dir(&pgo_dir).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "profraw")),
        "no .profraw written"
    );

    p.ok(&["setup", "use", "-Db_pgo=use", &pgo_arg]);
    let out = p.ok(&["compile", "-C", "use"]);
    assert!(pgo_dir.join("merged.profdata").exists(), "merged.profdata missing: {out}");
    p.ok(&["test", "-C", "use", "--no-rebuild"]);

    // Verify the static function got a profile entry in merged.profdata.
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
    let profdata = std::env::var("XCLANG_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(home).join(".local/xclang"))
        .join(format!("bin/llvm-profdata{}", std::env::consts::EXE_SUFFIX));
    if profdata.is_file() {
        let show = std::process::Command::new(&profdata)
            .args(["show", "--all-functions", "--counts"])
            .arg(pgo_dir.join("merged.profdata"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&show.stdout);
        assert!(text.contains("hot_static"), "static function missing from profdata:\n{text}");
    }

    // New profiles trigger a recompile on `use`.
    std::thread::sleep(std::time::Duration::from_millis(25));
    p.ok(&["test", "-C", "gen", "--no-rebuild"]);
    let out = p.ok(&["compile", "-C", "use"]);
    assert!(out.contains("Merged") && out.contains("main.c"), "expected merge & recompile, got: {out}");

    // 3. `auto` in one command (uses sibling folder `auto-pgo-gen`).
    let auto_dir = p.dir.join("auto_profiles");
    let auto_arg = format!("-Db_pgo_dir={}", auto_dir.to_string_lossy().replace('\\', "/"));
    p.ok(&["setup", "auto", "-Db_pgo=auto", &auto_arg]);
    let out = p.ok(&["compile", "-C", "auto"]);
    assert!(out.contains("PGO auto") && auto_dir.join("merged.profdata").exists(), "{out}");
    assert!(p.dir.join("auto-pgo-gen").is_dir(), "expected sibling auto-pgo-gen dir");
    p.ok(&["test", "-C", "auto", "--no-rebuild"]);

    // Second compile reuses existing profiles.
    let out = p.ok(&["compile", "-C", "auto"]);
    assert!(!out.contains("PGO auto") && out.contains("no work to do"), "{out}");

    // `--retrain` collects fresh profiles.
    let out = p.ok(&["compile", "-C", "auto", "--retrain"]);
    assert!(out.contains("PGO auto") && out.contains("Merged"), "{out}");

    // 4. `auto` with no tests or benchmarks fails clearly.
    let pn = Project::new(
        "pgo_auto_no_tests",
        &[
            ("kaon.build", "project('pgo', 'c')\nexecutable('app', 'main.c')\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    pn.ok(&["setup", "auto", "-Db_pgo=auto"]);
    let (ok, out) = pn.kaon(&["compile", "-C", "auto"], &[]);
    assert!(!ok && out.contains("benchmark or test"), "expected error for no tests, got: {out}");
}

#[test]
fn runtimes_from_source_hardening_and_cache() {
    if !can_build() || !has_xclang() {
        return;
    }
    // Reject invalid combinations quickly.
    let p_err = Project::new(
        "runtimes_reject",
        &[
            ("kaon.build", "project('rt', 'cpp')\nexecutable('app', 'main.cpp')\n"),
            ("main.cpp", "int main() { return 0; }\n"),
        ],
    );
    let (ok, out) = p_err.kaon(&["setup", "b1", "-Db_runtimes=source", "-Db_stdlib=platform"], &[]);
    assert!(!ok && out.contains("b_stdlib=platform"), "{out}");
    let (ok, out) = p_err.kaon(&["setup", "b2", "-Db_target=x86_64-w64-mingw32", "-Db_sanitize=memory"], &[]);
    assert!(!ok && out.contains("doesn't have sanitizer `memory`"), "{out}");

    // Build hardened libc++ from source and verify it catches an out-of-bounds vector[] access.
    let p = Project::new(
        "runtimes_hardened",
        &[
            (
                "kaon.build",
                "project('rt', 'cpp', default_options: ['cpp_std=c++20', 'buildtype=release'])\n\
                 executable('app', 'main.cpp')\n",
            ),
            (
                "main.cpp",
                "#include <vector>\nint main() { std::vector<int> v{1, 2, 3}; volatile int x = v[5]; return x; }\n",
            ),
        ],
    );
    p.ok(&["setup", "build", "-Db_runtimes=source", "-Db_libcxx_hardening=debug"]);
    p.ok(&["compile", "-C", "build"]);
    let exe = p.dir.join(format!("build/app{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(&exe).output().unwrap();
    assert!(!out.status.success(), "expected hardened libc++ to trap on v[5]");

    // A second project with the same options must reuse the cached runtime without rebuilding.
    let p2 = Project::new(
        "runtimes_hardened_cached",
        &[
            (
                "kaon.build",
                "project('rt2', 'cpp', default_options: ['cpp_std=c++20', 'buildtype=release'])\n\
                 executable('app', 'main.cpp')\n",
            ),
            ("main.cpp", "#include <vector>\nint main() { std::vector<int> v{1}; return v[0] - 1; }\n"),
        ],
    );
    let out = p2.ok(&["setup", "build", "-Db_runtimes=source", "-Db_libcxx_hardening=debug"]);
    assert!(!out.contains("Building C++ runtime from source"), "expected cache hit, got: {out}");
    p2.ok(&["compile", "-C", "build"]);
}

#[test]
fn msan_in_wsl() {
    if !can_build() || !has_xclang() || !has_wsl() {
        return;
    }
    let p = Project::new(
        "msan_in_wsl",
        &[
            (
                "kaon.build",
                "project('msan', 'cpp', default_options: ['cpp_std=c++20'])\nexecutable('app', 'main.cpp')\n",
            ),
            (
                "main.cpp",
                "#include <iostream>\nint main() { int x; if (x == 42) std::cout << \"hit\\n\"; return 0; }\n",
            ),
        ],
    );
    p.ok(&["setup", "build", "-Db_target=x86_64-unknown-linux-gnu", "-Db_sanitize=memory"]);
    p.ok(&["compile", "-C", "build"]);
    let out = run_in_wsl(&p.dir.join("build/app"), &[]);
    assert!(
        out.contains("MemorySanitizer: use-of-uninitialized-value"),
        "expected MSan error in WSL, got: {out}"
    );
}

/// How often something was built, from the output of `compile`.
fn count(out: &str, what: &str) -> usize {
    out.lines().filter(|l| l.starts_with('[') && l.contains(what)).count()
}

#[test]
fn language() {
    let p = Project::new(
        "language",
        &[
            (
                "kaon.build",
                r#"project('language', version: '1.2.3', default_options: {'list': 'a,b'})
assert(meson.project_version().version_compare('>=1.2') and not '1.10'.version_compare('<1.9'))
assert(get_option('list') == ['a', 'b'] and get_option('feature').auto() and get_option('number') == 7)
assert('@0@ @1@'.format('a', [1, 'b', true]) == 'a [1, \'b\', true]')
assert(['a', 'b', 'c'].slice(step: -1) == ['c', 'b', 'a'] and 'x' / '/y' == '/y' and '/x' / '' == '/x/')
assert(-7 / 2 == -4 and -7 % 2 == 1 and 0x10 == 16 and 5.to_string(fill: 3) == '005')
d = {'b': 1} + {'a': 2, 'b': 3}
assert(d.keys() == ['a', 'b'] and d['b'] == 3 and d.get('c', 9) == 9 and 'a' in d and 'c' not in d)
n = 0
foreach k, v : d
  if v == 2
    continue
  endif
  n += v
endforeach
assert(n == 3)
x = disabler()
if x
  error('a disabler is not true')
else
  error('nor false')
endif
assert(is_disabler([x][0]) and not x.found() and is_disabler(files(x)))
copy = configuration_data({'A': 1})
other = copy
other.set('A', 2)
assert(copy.get('A') == 1)
name = 'f'
assert(f'@name@@@name@@' == 'f@f@')
subdir('sub')
assert(from_sub == 'sub')
subdir_done()
error('not reached')
"#,
            ),
            (
                "kaon.options",
                "option('list', type: 'array', choices: ['a', 'b', 'c'])\noption('feature', type: 'feature')\n\
                 option('number', type: 'integer', value: 7, min: 1, max: 9)\n",
            ),
            ("sub/kaon.build", "from_sub = meson.current_source_dir().split('/')[-1]\n"),
        ],
    );
    p.ok(&["setup", "build"]);
    let (ok, out) = p.kaon(&["setup", "build", "-Dnumber=10"], &[]);
    assert!(!ok && out.contains("option `number`"), "{out}");
    let (ok, out) = p.kaon(&["setup", "build", "-Dnope=1"], &[]);
    assert!(!ok && out.contains("unknown option `nope`"), "{out}");
}

#[test]
fn errors_say_where() {
    let p = Project::new("errors", &[]);
    for (text, message) in [
        ("project('x')\n\nfoo()\n", "kaon.build:3: unknown function `foo`"),
        ("project('x')\na = [1,\n  2\nb = 3\n", "kaon.build:4: unexpected `b`"),
        ("project('x')\nmessage(y)\n", "kaon.build:2: unknown variable `y`"),
        ("project('x')\nsubdir('s')\n", "s/kaon.build:2: can't add a string to a number"),
        ("project('x')\nmessage('x', chek: true)\n", "doesn't support the argument `chek`"),
        ("project('x', meson_version: '>=9')\n", "needs Meson >=9"),
        ("project('x', 'fortran')\n", "doesn't support the language `fortran`"),
    ] {
        p.write("kaon.build", text);
        p.write("s/kaon.build", "\nx = 1 + 'a'\n");
        let (ok, out) = p.kaon(&["setup", "build"], &[]);
        assert!(!ok && out.contains(message), "expected {message:?} in:\n{out}");
    }
}

/// Generated files, quoting, tests, and what is built again after which change. The folder has a space in its name.
#[test]
fn build_and_test() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "build and test",
        &[
            (
                "kaon.build",
                r#"project('demo', 'c', 'cpp', default_options: ['cpp_std=c++20', 'warning_level=2'])
py = import('python').find_installation()
conf = configure_file(input: 'conf.h.in', output: 'conf.h', configuration: {'NAME': 'demo', 'N': 3})
gen = custom_target(output: 'gen.h', input: 'gen.py', command: [py, '@INPUT@', '@OUTPUT@'], depend_env: 'KAON_TEST')
custom_target(output: 'cap.txt', command: [py, '-c', '''
import os
print("two lines", os.environ["E1"])'''], capture: true, env: {'E1': 'v "q" $x'}, build_by_default: true)
subdir('lib')
exe = executable('my app', 'main.cpp', gen, conf, link_with: [stat, shar], dependencies: dependency('threads'),
  cpp_pch: 'pch.h', cpp_args: ['-DTEXT="a b"', '-DDOLLAR="$x"', '-DSLASH="c\\d"'])
test('runs', exe, args: ['x y'], suite: 'a')
test('fails', exe, args: 'fail', should_fail: true, suite: 'b')
test('slow', py, args: ['-c', 'import time; time.sleep(9)'], timeout: 1, suite: 'c')
"#,
            ),
            ("conf.h.in", "#define NAME \"@NAME@\"\n#mesondefine N\n#mesondefine MISSING\n"),
            (
                "gen.py",
                "import sys, os\nopen(sys.argv[1], 'w').write('#define GEN \"%s\"\\n' % os.environ.get('KAON_TEST', 'unset'))\n",
            ),
            (
                "lib/kaon.build",
                "stat = static_library('stat', 'a.c', 'b.c')\nshar = shared_library('shar', 'c.cpp', link_with: stat)\n",
            ),
            ("lib/a.c", "int a(void) { return 1; }\n"),
            ("lib/b.c", "int b(void) { return 2; }\n"),
            (
                "lib/c.cpp",
                "extern \"C\" int a();\n#ifdef _WIN32\n__declspec(dllexport)\n#endif\nint c() { return a() + 3; }\n",
            ),
            ("pch.h", "#include <cstdio>\n#include <cstring>\n"),
            (
                "main.cpp",
                "#include \"conf.h\"\n#include \"gen.h\"\nextern \"C\" { int a(); int b(); }\nint c();\n\
                 int main(int n, char **v) {\n  printf(\"%s %d %s %s %s %s %d\\n\", NAME, N, GEN, TEXT, DOLLAR, SLASH, a() + b() + c());\n\
                 return n > 1 && !strcmp(v[1], \"fail\");\n}\n",
            ),
        ],
    );
    p.ok(&["setup", "build"]);
    p.ok(&["compile", "-C", "build"]);
    assert_eq!(p.read("build/cap.txt").trim(), "two lines v \"q\" $x");
    let run = |env: &[(&str, &str)]| {
        let out = p.ok_env(&["test", "-C", "build", "--suite", "a", "-v"], env);
        out.lines().find(|l| l.starts_with("demo ")).unwrap_or_else(|| panic!("{out}")).to_string()
    };
    assert_eq!(run(&[]), "demo 3 unset a b $x c\\d 7");
    let (ok, out) = p.kaon(&["test", "-C", "build"], &[]);
    assert!(!ok && out.contains("Ok: 2  Failed: 0  Skipped: 0  Timed out: 1"), "{out}");

    // Nothing to do, until the variable changes.
    let out = p.ok(&["compile", "-C", "build"]);
    assert!(out.contains("no work to do"), "{out}");
    let env = [("KAON_TEST", "set")];
    let out = p.ok_env(&["compile", "-C", "build"], &env);
    assert_eq!((count(&out, "Generating"), count(&out, "Compiling"), count(&out, "Linking")), (1, 1, 1), "{out}");
    assert!(p.ok_env(&["compile", "-C", "build"], &env).contains("no work to do"));
    assert_eq!(run(&env), "demo 3 set a b $x c\\d 7");

    // A step may leave its output as it was, with an old time stamp. Configuring again doesn't make that a reason to run it.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(1 << 30);
    std::fs::File::options().write(true).open(p.dir.join("build/gen.h")).unwrap().set_modified(old).unwrap();
    for args in [&["compile", "-C", "build"][..], &["setup", "build"], &["compile", "-C", "build"]] {
        let out = p.ok_env(args, &env);
        assert!(args[0] == "setup" || out.contains("no work to do"), "{out}");
    }

    // A source that is no longer listed also leaves the library.
    p.write("lib/kaon.build", "stat = static_library('stat', 'a.c')\nshar = shared_library('shar', 'c.cpp', link_with: stat)\n");
    let (ok, out) = p.kaon(&["compile", "-C", "build"], &[]);
    assert!(!ok && out.contains("undefined symbol: b") || out.contains("undefined reference to `b'"), "{out}");
}

#[test]
fn subprojects() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "subprojects",
        &[
            (
                "kaon.build",
                "project('main', 'c', default_options: ['c_std=c17', 'sub:value=2'])\n\
                 dep = dependency('kaon-no-such-thing', fallback: ['sub', 'sub_dep'])\nassert(dep.version() == '4')\n\
                 assert(meson.project_name() == 'main' and get_option('c_std') == 'c17')\n\
                 assert(not subproject('missing', required: false).found())\nrun_target('t', command: ['clang', '--version'])\n\
                 test('main', executable('main', 'main.c', dependencies: dep))\n",
            ),
            ("main.c", "#include \"sub.h\"\nint main(void) { return sub() == 2 ? 0 : 1; }\n"),
            (
                "subprojects/sub/kaon.build",
                "project('sub', 'c', version: '4', default_options: ['c_std=c99', 'value=1'])\n\
                 assert(meson.project_name() == 'sub' and get_option('c_std') == 'c99' and get_option('value') == 2)\n\
                 run_target('t', command: ['clang', '--version'])\n\
                 lib = static_library('sub', 'sub.c', c_args: '-DVALUE=@0@'.format(get_option('value')))\n\
                 sub_dep = declare_dependency(link_with: lib, include_directories: include_directories('include'))\n",
            ),
            ("subprojects/sub/kaon.options", "option('value', type: 'integer', value: 0)\n"),
            ("subprojects/sub/include/sub.h", "int sub(void);\n"),
            ("subprojects/sub/sub.c", "#include \"include/sub.h\"\nint sub(void) { return VALUE; }\n"),
        ],
    );
    p.ok(&["setup", "build"]);
    p.ok(&["test", "-C", "build"]);
    let steps = p.read("build/build.shuriken");
    assert!(steps.contains("-std=c17") && steps.contains("-std=c99"));
}

/// Rust in all kinds of targets, on its own and together with C and C++.
#[test]
fn rust() {
    if !can_build() || !has("rustc") {
        return;
    }
    let p = Project::new(
        "rust",
        &[
            (
                "kaon.build",
                r#"project('mix', 'rust', 'c', 'cpp', default_options: ['rust_std=2021', 'cpp_std=c++17'])
rust = import('rust')
assert(meson.get_compiler('rust').get_id() == 'rustc')
c_lib = static_library('c-part', 'part.c')
cpp_lib = static_library('cpp-part', 'part.cpp', link_with: c_lib)
gen = custom_target(output: 'made.rs', command: [import('python').find_installation(), '-c',
  'print("pub const MADE: i32 = 5;")'], capture: true)
macros = rust.proc_macro('make-it', 'macro.rs')
# Uses C and C++, a macro, and a generated module.
lib = static_library('my-lib', 'lib.rs', gen, link_with: [cpp_lib, macros],
  rust_args: ['--cfg', 'with_c'], rust_dependency_map: {'make-it': 'maker'})
rust.test('unit', lib, suite: 'unit')
test('exe', executable('exe', 'main.rs', link_with: lib))
# Rust with the main program in C++, in one target.
test('mixed', executable('mixed', 'mixed.rs', 'mixed.cpp'))
# Rust for C, as a static and as a shared library.
for_c = static_library('for_c', 'for_c.rs', link_with: c_lib, rust_abi: 'c')
test('static-in-c', executable('static-in-c', 'use.c', link_with: for_c))
shared = shared_library('for_c_shared', 'for_c.rs', link_with: c_lib, rust_abi: 'c')
test('shared-in-c', executable('shared-in-c', 'use.c', link_with: shared))
# A shared library for Rust, which shares the standard library.
dyn = shared_library('dyn', 'dyn.rs')
test('dylib', executable('use-dyn', 'use_dyn.rs', link_with: dyn))
"#,
            ),
            ("part.c", "int c_part(void) { return 1; }\n"),
            (
                "part.cpp",
                "#include <string>\nextern \"C\" int c_part(void);\n\
                 extern \"C\" int cpp_part(const char *s) { return (int) std::string(s).size() + c_part(); }\n",
            ),
            (
                "macro.rs",
                "extern crate proc_macro;\nuse proc_macro::TokenStream;\n#[proc_macro]\n\
                 pub fn seven(_: TokenStream) -> TokenStream { \"7\".parse().unwrap() }\n",
            ),
            (
                "lib.rs",
                "#[path = \"build/made.rs\"]\nmod made;\n#[cfg(with_c)]\nextern \"C\" { fn cpp_part(s: *const std::ffi::c_char) -> i32; }\n\
                 pub fn sum() -> i32 { unsafe { cpp_part(c\"abc\".as_ptr()) + made::MADE + maker::seven!() } }\n\
                 pub fn env() -> &'static str { option_env!(\"KAON_TEST\").unwrap_or(\"unset\") }\n\
                 #[test]\nfn adds() { assert_eq!(sum(), 16); }\n",
            ),
            ("main.rs", "fn main() { println!(\"{} {}\", my_lib::sum(), my_lib::env()); assert_eq!(my_lib::sum(), 16); }\n"),
            (
                "mixed.rs",
                "extern \"C\" { fn from_cpp() -> i32; }\nfn main() { assert_eq!(unsafe { from_cpp() }, 3); }\n",
            ),
            ("mixed.cpp", "#include <vector>\nextern \"C\" int from_cpp() { return (int) std::vector<int>(3).size(); }\n"),
            (
                "for_c.rs",
                "extern \"C\" { fn c_part() -> i32; }\n#[no_mangle]\n\
                 pub extern \"C\" fn answer() -> i32 { format!(\"{}\", 41 + unsafe { c_part() }).parse().unwrap() }\n",
            ),
            ("use.c", "int answer(void);\nint main(void) { return answer() == 42 ? 0 : 1; }\n"),
            ("dyn.rs", "pub fn name() -> String { \"dyn\".to_string() }\n"),
            ("use_dyn.rs", "fn main() { assert_eq!(dyn_::name(), \"dyn\"); }\nextern crate r#dyn as dyn_;\n"),
        ],
    );
    p.ok(&["setup", "build"]);
    p.ok(&["test", "-C", "build"]);
    assert!(p.ok(&["compile", "-C", "build"]).contains("no work to do"));
    assert!(p.read("build/rust-project.json").contains("\"display_name\": \"my_lib\""));

    // The variable that the library reads with option_env!() builds what uses it again.
    let env = [("KAON_TEST", "set")];
    let out = p.ok_env(&["test", "-C", "build", "exe", "-v"], &env);
    assert!(out.contains("16 set"), "{out}");
    assert!(p.ok_env(&["compile", "-C", "build"], &env).contains("no work to do"));

    // C can't use a library that is only for Rust.
    let text = p.read("kaon.build");
    p.write("kaon.build", &(text + "executable('bad', 'use.c', link_with: lib)\n"));
    let (ok, out) = p.kaon(&["setup", "build"], &[]);
    assert!(!ok && out.contains("only Rust can use the library `my-lib`"), "{out}");
}

/// `kaon.build` and `kaon.options` take precedence when both exist; `meson.build` and `meson.options` are read as fallback.
#[test]
fn kaon_files() {
    let p = Project::new(
        "kaon files",
        &[
            (
                "kaon.build",
                "project('own', version: '2.5', kaon_version: '>=0.1')\n\
                 assert(kaon.project_version() == '2.5' and get_option('from') == 'kaon')\n\
                 assert(kaon.version() != meson.version())\nsubdir('a')\nassert(a == 'kaon')\n\
                 subdir('b')\nassert(b == 'meson')\n\
                 assert(subproject('sub').get_variable('from') == 'sub')\nmessage('all read')\n",
            ),
            ("kaon.options", "option('from', type: 'string', value: 'kaon')\n"),
            ("meson.build", "project('own')\nerror('the one of Meson')\n"),
            ("meson.options", "option('from', type: 'string', value: 'meson')\n"),
            ("a/kaon.build", "a = 'kaon'\n"),
            ("a/meson.build", "a = 'meson'\n"),
            ("b/meson.build", "b = 'meson'\n"),
            ("subprojects/sub/kaon.build", "project('sub')\nfrom = get_option('from')\n"),
            ("subprojects/sub/kaon.options", "option('from', type: 'string', value: 'sub')\n"),
        ],
    );
    assert!(p.ok(&["setup", "build"]).contains("all read"));
    p.write("kaon.build", "project('own')\nsubdir('missing')\n");
    let (ok, out) = p.kaon(&["setup", "build"], &[]);
    assert!(!ok && out.contains("the folder `missing` has no kaon.build or meson.build"), "{out}");
    p.write("kaon.build", "project('own', kaon_version: '>=99')\n");
    let (ok, out) = p.kaon(&["setup", "build"], &[]);
    assert!(!ok && out.contains("kaon.build:1") && out.contains("needs Kaon >=99"), "{out}");
    p.write("kaon.build", "project('own')\nkaon = 1\n");
    assert!(p.kaon(&["setup", "build"], &[]).1.contains("`kaon` can't be assigned"));
}

/// Pure `meson.build` + `meson.options` / `meson_options.txt` configurations and compatible optimizations.
#[test]
fn meson_configurations_and_compatible_optimizations() {
    let p = Project::new(
        "meson config",
        &[
            (
                "meson.build",
                "project('mproj', 'c', version: '1.0', meson_version: '>=1.0')\n\
                 kaon = 'user_var'\n\
                 assert(kaon == 'user_var')\n\
                 assert(get_option('greeting') == 'hi')\n\
                 exe = executable('app', 'main.c', 'helper.c')\n\
                 test('smoke', exe)\n",
            ),
            ("meson_options.txt", "option('greeting', type: 'string', value: 'hi')\n"),
            ("main.c", "int helper(void);\nint main(void) { return helper() == 42 ? 0 : 1; }\n"),
            ("helper.c", "int helper(void) { return 42; }\n"),
        ],
    );
    if !can_build() {
        return;
    }
    p.ok(&["setup", "build", "-Dunity=smart", "-Dgreeting=hi"]);
    p.ok(&["compile", "-C", "build", "--cas"]);
    assert!(p.ok(&["test", "-C", "build"]).contains("smoke"));
    assert!(p.ok(&["introspect", "-C", "build", "--projectinfo"]).contains("mproj"));
    assert!(p.ok(&["optimize", "-C", "build", "--json"]).contains("\"kaon\": \"optimize\""));
}

/// Native `CMakeLists.txt` configuration and compatible optimizations.
#[test]
fn cmake_configurations_and_compatible_optimizations() {
    let p = Project::new(
        "cmake config",
        &[
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.20)\n\
                 project(cproj VERSION 1.0 LANGUAGES C)\n\
                 enable_testing()\n\
                 add_executable(app main.c helper.c)\n\
                 add_test(NAME smoke COMMAND app)\n",
            ),
            ("main.c", "int helper(void);\nint main(void) { return helper() == 42 ? 0 : 1; }\n"),
            ("helper.c", "int helper(void) { return 42; }\n"),
        ],
    );
    if !can_build() {
        return;
    }
    p.ok(&["setup", "build", "-Dunity=smart"]);
    p.ok(&["compile", "-C", "build", "--cas"]);
    assert!(p.ok(&["test", "-C", "build"]).contains("smoke"));
    assert!(p.ok(&["introspect", "-C", "build", "--projectinfo"]).contains("cproj"));
    assert!(p.ok(&["optimize", "-C", "build", "--json"]).contains("\"kaon\": \"optimize\""));
}

/// Advanced LLVM-style CMake options: preload initial cache, typed `-DVAR:TYPE=VAL`,
/// `cmake_dependent_option`, per-config flags, and parallel link job pools.
#[test]
fn cmake_advanced_llvm_options() {
    let p = Project::new(
        "cmake llvm opts",
        &[
            (
                "caches/Release.cmake",
                "set(CMAKE_BUILD_TYPE Release CACHE STRING \"\")\n\
                 set(LLVM_ENABLE_ASSERTIONS OFF CACHE BOOL \"\")\n\
                 set(LLVM_PARALLEL_LINK_JOBS 2 CACHE STRING \"\")\n",
            ),
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.20)\n\
                 project(llvm_mini VERSION 1.0 LANGUAGES C)\n\
                 include(CMakeDependentOption)\n\
                 option(LLVM_ENABLE_ASSERTIONS \"Enable assertions\" ON)\n\
                 option(LLVM_OPTIMIZED_TABLEGEN \"Optimize tablegen\" OFF)\n\
                 cmake_dependent_option(LLVM_EXTRA_CHECKS \"Extra checks\" ON \"LLVM_ENABLE_ASSERTIONS;NOT LLVM_OPTIMIZED_TABLEGEN\" OFF)\n\
                 enable_testing()\n\
                 add_executable(tool main.c)\n\
                 if(LLVM_EXTRA_CHECKS)\n\
                   target_compile_definitions(tool PRIVATE EXTRA_CHECKS=1)\n\
                 endif()\n\
                 if(LLVM_OPTIMIZED_TABLEGEN)\n\
                   target_compile_definitions(tool PRIVATE OPT_TBLGEN=1)\n\
                 endif()\n\
                 add_test(NAME llvm_smoke COMMAND tool)\n",
            ),
            (
                "main.c",
                "#include <stdio.h>\n\
                 int main(void) {\n\
                 #if defined(EXTRA_CHECKS)\n\
                   return 1;\n\
                 #endif\n\
                 #if !defined(OPT_TBLGEN) || !defined(K_REL_FLAG) || !defined(NDEBUG)\n\
                   return 2;\n\
                 #endif\n\
                 #if !defined(LLVM_ENABLE_REVERSE_ITERATION) || LLVM_ENABLE_ABI_BREAKING_CHECKS != 0\n\
                   return 3;\n\
                 #endif\n\
                   return 0;\n\
                 }\n",
            ),
        ],
    );
    if !can_build() {
        return;
    }
    p.ok(&[
        "setup",
        "build",
        "-C",
        "caches/Release.cmake",
        "-DLLVM_OPTIMIZED_TABLEGEN:BOOL=ON",
        "-DCMAKE_C_FLAGS_RELEASE:STRING=-DK_REL_FLAG=1",
        "-DLLVM_REVERSE_ITERATION:BOOL=ON",
        "-DLLVM_ABI_BREAKING_CHECKS:STRING=FORCE_OFF",
        "-DLLVM_ENABLE_UNWIND_TABLES:BOOL=OFF",
        "-DUNUSED_VAR=1",
        "-UUNUSED_VAR",
    ]);
    p.ok(&["compile", "-C", "build"]);
    assert!(p.ok(&["test", "-C", "build"]).contains("llvm_smoke"));
}

/// End-to-end multi-component LLVM-style CMake tree:
/// chained `-C` caches, `PARSE_ARGV`, `separate_arguments`, `list(FILTER)`,
/// `configure_file`, generator expressions, static lib + exe, `configure` reconfigure,
/// `introspect`, and `optimize`.
#[test]
fn cmake_llvm_multi_component_tree() {
    let p = Project::new(
        "cmake llvm tree",
        &[
            (
                "caches/Base.cmake",
                "set(LOCAL_ONLY_VAR \"should_not_leak\")\n\
                 set(CMAKE_BUILD_TYPE Release CACHE STRING \"\")\n\
                 set(LLVM_ENABLE_ASSERTIONS OFF CACHE BOOL \"\")\n\
                 set(LLVM_TARGETS_TO_BUILD \"X86\" CACHE STRING \"\")\n",
            ),
            (
                "caches/Stage2.cmake",
                "set(LLVM_PARALLEL_LINK_JOBS 2 CACHE STRING \"\")\n\
                 set(LLVM_ENABLE_WERROR OFF CACHE BOOL \"\")\n",
            ),
            (
                "cmake/modules/AddMiniLLVM.cmake",
                "include(CMakeParseArguments)\n\
                 function(add_mini_llvm_library NAME)\n\
                   cmake_parse_arguments(PARSE_ARGV 1 ARG \"\" \"\" \"SRCS;LINK_COMPONENTS\")\n\
                   add_library(${NAME} STATIC ${ARG_SRCS})\n\
                   if(ARG_LINK_COMPONENTS)\n\
                     target_link_libraries(${NAME} PUBLIC ${ARG_LINK_COMPONENTS})\n\
                   endif()\n\
                 endfunction()\n",
            ),
            (
                "config.h.in",
                "#define MINI_LLVM_IDENT \"@MINI_IDENT@\"\n\
                 #cmakedefine01 HAVE_X86_TARGET\n",
            ),
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.20)\n\
                 project(MiniLLVM VERSION 19.1.0 LANGUAGES C)\n\
                 list(APPEND CMAKE_MODULE_PATH \"${CMAKE_CURRENT_SOURCE_DIR}/cmake/modules\")\n\
                 include(AddMiniLLVM)\n\
                 include(CheckIPOSupported)\n\
                 check_ipo_supported(RESULT IPO_OK)\n\
                 set(HAVE_X86_TARGET OFF)\n\
                 if(\"X86\" IN_LIST LLVM_TARGETS_TO_BUILD)\n\
                   set(HAVE_X86_TARGET ON)\n\
                 endif()\n\
                 string(MAKE_C_IDENTIFIER \"mini-llvm-19\" MINI_IDENT)\n\
                 configure_file(config.h.in config.h @ONLY)\n\
                 enable_testing()\n\
                 add_subdirectory(lib/Support)\n\
                 add_subdirectory(lib/Target/X86)\n\
                 add_subdirectory(tools/opt)\n",
            ),
            (
                "lib/Support/CMakeLists.txt",
                "add_mini_llvm_library(MiniLLVMSupport SRCS support.c)\n\
                 target_include_directories(MiniLLVMSupport PUBLIC \"${CMAKE_CURRENT_SOURCE_DIR}\")\n",
            ),
            (
                "lib/Support/support.h",
                "int mini_support_val(void);\n",
            ),
            (
                "lib/Support/support.c",
                "#include \"support.h\"\nint mini_support_val(void) { return 20; }\n",
            ),
            (
                "lib/Target/X86/CMakeLists.txt",
                "add_mini_llvm_library(MiniLLVMX86 SRCS x86.c LINK_COMPONENTS MiniLLVMSupport)\n\
                 target_include_directories(MiniLLVMX86 PUBLIC \"${CMAKE_CURRENT_SOURCE_DIR}\")\n",
            ),
            (
                "lib/Target/X86/x86.h",
                "int mini_x86_val(void);\n",
            ),
            (
                "lib/Target/X86/x86.c",
                "#include \"x86.h\"\n#include \"support.h\"\nint mini_x86_val(void) { return mini_support_val() + 22; }\n",
            ),
            (
                "tools/opt/CMakeLists.txt",
                "add_executable(mini-opt main.c)\n\
                 target_include_directories(mini-opt PRIVATE \"${CMAKE_BINARY_DIR}\")\n\
                 target_link_libraries(mini-opt PRIVATE MiniLLVMX86)\n\
                 set(EXTRA_DEFS \"-DOPT_MAGIC=42 -DOPT_TAG=1\")\n\
                 separate_arguments(EXTRA_DEFS_LIST NATIVE_COMMAND \"${EXTRA_DEFS}\")\n\
                 target_compile_options(mini-opt PRIVATE ${EXTRA_DEFS_LIST})\n\
                 target_compile_definitions(mini-opt PRIVATE $<$<COMPILE_LANG_AND_ID:C,Clang,GNU>:CLANG_OR_GNU=1>)\n\
                 if(DEFINED LOCAL_ONLY_VAR)\n\
                   target_compile_definitions(mini-opt PRIVATE CACHE_LEAKED=1)\n\
                 endif()\n\
                 add_test(NAME mini_opt_smoke COMMAND mini-opt)\n",
            ),
            (
                "tools/opt/main.c",
                "#include <string.h>\n\
                 #include \"config.h\"\n\
                 #include \"x86.h\"\n\
                 int main(void) {\n\
                 #if defined(CACHE_LEAKED)\n\
                   return 1;\n\
                 #endif\n\
                 #if !defined(OPT_MAGIC) || OPT_MAGIC != 42 || !defined(CLANG_OR_GNU) || HAVE_X86_TARGET != 1\n\
                   return 2;\n\
                 #endif\n\
                   if (strcmp(MINI_LLVM_IDENT, \"mini_llvm_19\") != 0) return 3;\n\
                   return mini_x86_val() == OPT_MAGIC ? 0 : 4;\n\
                 }\n",
            ),
        ],
    );
    if !can_build() {
        return;
    }
    p.ok(&[
        "setup",
        "build",
        "-C",
        "caches/Base.cmake",
        "-C",
        "caches/Stage2.cmake",
        "-DLLVM_TARGETS_TO_BUILD:STRING=X86;AArch64",
        "-Dunity=smart",
    ]);
    p.ok(&["compile", "-C", "build"]);
    assert!(p.ok(&["test", "-C", "build"]).contains("mini_opt_smoke"));
    let targets = p.ok(&["introspect", "-C", "build", "--targets"]);
    assert!(targets.contains("MiniLLVMSupport"));
    assert!(targets.contains("MiniLLVMX86"));
    assert!(targets.contains("mini-opt"));
    assert!(p.ok(&["optimize", "-C", "build", "--json"]).contains("\"kaon\": \"optimize\""));

    // Reconfigure via `kaon configure` with -D and -U and re-verify
    p.ok(&["configure", "build", "-DLLVM_ENABLE_ASSERTIONS:BOOL=ON", "-UUNUSED_KEY"]);
    p.ok(&["compile", "-C", "build"]);
    assert!(p.ok(&["test", "-C", "build"]).contains("mini_opt_smoke"));
}

#[test]
fn cmake_llvm_tablegen_pipeline() {
    let p = Project::new(
        "cmake llvm tablegen",
        &[
            (
                "config.h.in",
                "#cmakedefine01 HAVE_STDIO_H\n\
                 #cmakedefine01 HAS_WALL\n",
            ),
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.20)\n\
                 project(MiniLLVMTableGen VERSION 20.0.0 LANGUAGES C)\n\
                 include(CheckIncludeFile)\n\
                 include(CheckCCompilerFlag)\n\
                 include(GenerateExportHeader)\n\
                 check_include_file(stdio.h HAVE_STDIO_H)\n\
                 check_c_compiler_flag(-Wall HAS_WALL)\n\
                 configure_file(config.h.in config.h @ONLY)\n\
                 enable_testing()\n\
                 add_subdirectory(utils/TableGen)\n\
                 add_subdirectory(lib/Core)\n\
                 add_subdirectory(tools/llc)\n",
            ),
            (
                "utils/TableGen/CMakeLists.txt",
                "add_executable(mini-tblgen mini_tblgen.c)\n",
            ),
            (
                "utils/TableGen/mini_tblgen.c",
                "#include <stdio.h>\n\
                 #include <string.h>\n\
                 int main(int argc, char **argv) {\n\
                   const char *inc_out = NULL;\n\
                   const char *src_out = NULL;\n\
                   for (int i = 1; i + 1 < argc; i++) {\n\
                     if (strcmp(argv[i], \"-inc\") == 0) inc_out = argv[++i];\n\
                     else if (strcmp(argv[i], \"-src\") == 0) src_out = argv[++i];\n\
                   }\n\
                   if (!inc_out || !src_out) return 1;\n\
                   FILE *f = fopen(inc_out, \"w\");\n\
                   if (!f) return 2;\n\
                   fprintf(f, \"#define INTRINSIC_MAGIC 1337\\n\");\n\
                   fclose(f);\n\
                   f = fopen(src_out, \"w\");\n\
                   if (!f) return 3;\n\
                   fprintf(f, \"#include \\\"Intrinsics.inc\\\"\\nint intrinsic_val(void) { return INTRINSIC_MAGIC; }\\n\");\n\
                   fclose(f);\n\
                   return 0;\n\
                 }\n",
            ),
            (
                "lib/Core/Intrinsics.td",
                "def int_magic : Intrinsic<1337>;\n",
            ),
            (
                "lib/Core/CMakeLists.txt",
                "set(INC_OUT \"${CMAKE_CURRENT_BINARY_DIR}/Intrinsics.inc\")\n\
                 set(SRC_OUT \"${CMAKE_CURRENT_BINARY_DIR}/intrinsics_gen.c\")\n\
                 add_custom_command(\n\
                   OUTPUT \"${INC_OUT}\" \"${SRC_OUT}\"\n\
                   COMMAND $<TARGET_FILE:mini-tblgen> -inc \"${INC_OUT}\" -src \"${SRC_OUT}\"\n\
                   DEPENDS mini-tblgen Intrinsics.td\n\
                   COMMENT \"Building Intrinsics.inc and intrinsics_gen.c with mini-tblgen\"\n\
                 )\n\
                 add_custom_target(intrinsics_gen DEPENDS \"${INC_OUT}\")\n\
                 add_library(MiniCore STATIC core.c \"${SRC_OUT}\")\n\
                 add_dependencies(MiniCore intrinsics_gen)\n\
                 generate_export_header(MiniCore BASE_NAME mini_core)\n\
                 target_include_directories(MiniCore PUBLIC \"${CMAKE_CURRENT_SOURCE_DIR}\" \"${CMAKE_CURRENT_BINARY_DIR}\")\n",
            ),
            (
                "lib/Core/core.h",
                "int core_compute(void);\n",
            ),
            (
                "lib/Core/core.c",
                "#include \"core.h\"\n\
                 #include \"mini_core_export.h\"\n\
                 #include \"Intrinsics.inc\"\n\
                 #ifndef MINI_CORE_EXPORT_H\n\
                 #error missing export header\n\
                 #endif\n\
                 int intrinsic_val(void);\n\
                 int core_compute(void) { return intrinsic_val() + 42; }\n",
            ),
            (
                "tools/llc/CMakeLists.txt",
                "add_executable(mini-llc main.c)\n\
                 target_include_directories(mini-llc PRIVATE \"${CMAKE_BINARY_DIR}\")\n\
                 target_link_libraries(mini-llc PRIVATE MiniCore)\n\
                 add_test(NAME mini_llc_smoke COMMAND mini-llc)\n",
            ),
            (
                "tools/llc/main.c",
                "#include \"config.h\"\n\
                 #include \"core.h\"\n\
                 int main(void) {\n\
                 #if HAVE_STDIO_H != 1 || HAS_WALL != 1\n\
                   return 1;\n\
                 #endif\n\
                   return core_compute() == 1379 ? 0 : 2;\n\
                 }\n",
            ),
        ],
    );
    if !can_build() {
        return;
    }
    let out = p.ok(&["setup", "build", "-Dunity=smart"]);
    assert!(out.contains("native fast-path"), "expected native fast-path, got:\n{out}");
    p.ok(&["compile", "-C", "build"]);
    assert!(p.ok(&["test", "-C", "build"]).contains("mini_llc_smoke"));
    assert!(p.ok(&["optimize", "-C", "build", "--json"]).contains("\"kaon\": \"optimize\""));
}

/// `--rev` and `--save`: programs of other versions, next to those of today.
#[test]
fn other_versions() {
    if !can_build() || !has("git") {
        return;
    }
    let build = "project('versions', 'c')\nlib = shared_library('part', 'lib/part.c')\n\
                 exe = executable('app', 'main.c', link_with: lib)\nexecutable('other', 'other.c')\ntest('t', exe)\n";
    let part = |n: u8| {
        let export = "#ifdef _WIN32\n__declspec(dllexport)\n#endif\n";
        format!("{export}int part(void) {{ return {n}; }}\n")
    };
    let main = "#include <stdio.h>\nint part(void);\nint main(void) { printf(\"%d\\n\", part()); return 0; }\n";
    let p = Project::new(
        "other versions",
        // The project is not at the top of the repository.
        &[
            ("code/kaon.build", build),
            ("code/lib/part.c", &part(1)),
            ("code/main.c", main),
            ("code/other.c", "int main(void) { return 0; }\n"),
        ],
    );
    let git = |dir: &str, args: &[&str]| {
        let user = ["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false"];
        let o = Command::new("git").args(user).args(args).current_dir(p.dir.join(dir)).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    git(".", &["init", "-q"]);
    git(".", &["add", "code"]);
    git(".", &["commit", "-q", "-m", "one"]);
    p.write("code/lib/part.c", &part(2));
    git(".", &["commit", "-q", "-a", "-m", "two"]);
    // Neither committed, nor known to the first commit.
    p.write("code/lib/part.c", &part(3));
    p.write("code/profiles/fast.ini", "[built-in options]\noptimization = '2'\n");
    let before = git(".", &["status", "--porcelain"]);

    let code = p.dir.join("code");
    let ok = |args: &[&str]| {
        let (ok, out) = kaon(&code, args, &[]);
        assert!(ok, "kaon {args:?} failed:\n{out}");
        out
    };
    let exe = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let says = |folder: &Path| {
        let o = Command::new(folder.join(exe("app"))).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let saved = code.join("build/saved");
    ok(&["--save", "now"]);
    ok(&["--rev", "HEAD~1", "--save=old", "profile=fast"]);
    ok(&["--rev", "HEAD"]);
    let short = &git(".", &["rev-parse", "HEAD"])[..10];
    assert_eq!([says(&saved.join("now")), says(&saved.join("old")), says(&saved.join(short))], ["3", "1", "2"]);
    assert!(saved.join("old").join(exe("other")).exists());

    // Only one program, in another folder. What was built is still there.
    let out = ok(&["--rev", "HEAD~1", "profile=fast", "--save", "../bench/x", &exe("app")]);
    assert!(out.contains("no work to do"), "{out}");
    assert_eq!(says(&p.dir.join("bench/x")), "1");
    assert!(!p.dir.join("bench/x").join(exe("other")).exists());
    std::fs::remove_dir_all(p.dir.join("bench")).unwrap();

    let out = ok(&["test", "-v", "--rev", "HEAD~1"]);
    assert!(out.lines().any(|l| l == "1"), "{out}");
    // Later builds don't change what was saved, and git sees nothing of all this.
    p.write("code/lib/part.c", &part(4));
    ok(&[]);
    assert_eq!(says(&saved.join("now")), "3");
    assert_eq!(git(".", &["status", "--porcelain"]), before);

    for (args, what) in [
        (&["--rev", "nothing"][..], "there is no commit `nothing`"),
        (&["--rev", "HEAD", "-C", "build/default"], "without -C"),
        (&["--save", "build/default"], "the build folder itself"),
        (&["--save"], "--save needs a value"),
    ] {
        let (ok, out) = kaon(&code, args, &[]);
        assert!(!ok && out.contains(what), "{args:?}: {out}");
    }

    // A submodule has the files of the version that belongs to the commit.
    p.write("sub/value.h", "#define VALUE 10\n");
    git("sub", &["init", "-q"]);
    git("sub", &["add", "."]);
    git("sub", &["commit", "-q", "-m", "ten"]);
    p.write("code/lib/part.c", &("#include \"../../sub/value.h\"\n".to_string() + &part(5).replace('5', "VALUE")));
    git(".", &["add", "sub", "code/lib"]);
    git(".", &["commit", "-q", "-m", "with a submodule"]);
    p.write("sub/value.h", "#define VALUE 20\n");
    git("sub", &["commit", "-q", "-a", "-m", "twenty"]);
    ok(&["--rev", "HEAD", "--save", "ten"]);
    ok(&["--save", "twenty"]);
    assert_eq!([says(&saved.join("ten")), says(&saved.join("twenty"))], ["10", "20"]);
}

/// Building from the project's folder, without naming a build folder.
#[test]
fn from_project_folder() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "from project",
        &[
            (
                "kaon.build",
                "project('auto', 'c')\nexe = executable('app', 'main.c', c_args: '-DWHO=\"@0@ @1@ @2@\"'.format(\n  \
                 get_option('who'), get_option('loud'), get_option('extra').enabled()))\ntest('t', exe)\nsubdir('sub')\n",
            ),
            (
                "kaon.options",
                "option('who', type: 'string', value: 'nobody')\noption('loud', type: 'boolean', value: false)\n\
                 option('extra', type: 'feature')\n",
            ),
            ("main.c", "#include <stdio.h>\nint main(void) { puts(WHO); return 0; }\n"),
            ("sub/kaon.build", "x = 1\n"),
        ],
    );
    let says = |args: &[&str], what: &str| {
        let out = p.ok(&[&["test", "-v"], args].concat());
        assert!(out.lines().any(|l| l == what), "{args:?}: {out}");
    };
    assert_eq!(count(&p.ok(&[]), "Compiling"), 1);
    // Nothing is configured or built again.
    let out = p.ok(&[]);
    assert!(out.contains("no work to do") && !out.contains("Source folder"), "{out}");
    says(&[], "nobody false false");
    // Options have a folder of their own, and aren't remembered.
    says(&["who=me", "loud=yes", "extra=on"], "me true true");
    assert!(p.dir.join("build/extra-yes.loud-yes.who-me/build.shuriken").exists());
    assert!(p.ok(&["who=me", "loud=true", "extra=on"]).contains("no work to do"));
    assert!(p.ok(&[]).contains("no work to do"));
    // Also from a folder inside, and in the build folder.
    for d in ["sub", "build/default"] {
        let (ok, out) = kaon(&p.dir.join(d), &[], &[]);
        assert!(ok && out.contains("no work to do"), "{d}: {out}");
    }

    // custom.ini, then the profile, then the command line. A change of the files counts.
    p.write("custom.ini", "[project options]\nwho = 'custom'\nloud = true\n");
    p.write("profiles/fast.ini", "[project options]\nwho = 'fast'\n");
    says(&[], "custom true false");
    says(&["profile=fast"], "fast true false");
    says(&["profile=fast", "loud=no"], "fast false false");
    assert!(p.dir.join("build/fast.loud-no/build.shuriken").exists());
    let out = p.kaon(&["profile=slow"], &[]).1;
    assert!(out.contains("no profile `slow`: there is debug, fast, minsize"), "{out}");
    std::fs::remove_file(p.dir.join("custom.ini")).unwrap();
    says(&[], "nobody false false");

    // A mistake doesn't leave a folder.
    let (ok, out) = p.kaon(&["wo=me"], &[]);
    assert!(!ok && out.contains("unknown option `wo`") && !p.dir.join("build/wo-me").exists(), "{out}");

    assert!(p.ok(&["-c"]).contains("Cleaned"));
    assert!(p.ok(&["-c", "who=never"]).contains("Nothing to clean"));
    assert!(!p.dir.join("build/who-never").exists());
    assert_eq!(count(&p.ok(&["-j", "2", "all"]), "Compiling"), 1);
    assert!(p.ok(&["configure"]).contains("who"));
}

/// Objects come from the built-in cache if all they were made from is the same, also in another build folder or project.
#[test]
fn built_in_cache() {
    if !can_build() {
        return;
    }
    let build = "project('cached', 'c', 'cpp')\nexecutable('app', 'main.cpp', 'part.c')\n";
    let main = "extern \"C\" int part(void);\nint main() { return part(); }\n";
    let part = "#include \"value.h\"\nint part(void) { return V; }\n";
    let p = Project::new(
        "built-in cache",
        &[
            ("a/kaon.build", build),
            ("a/main.cpp", main),
            ("a/part.c", part),
            ("a/value.h", "#define V 1\n"),
            ("b/kaon.build", build),
            ("b/main.cpp", main),
            ("b/part.c", part),
            ("b/value.h", "#define V 2\n"),
        ],
    );
    let cache = p.dir.join("cache").to_string_lossy().into_owned();
    let env = [("CC", ""), ("CXX", ""), ("LITHIFY_DIR", cache.as_str())];
    // A source that was just written isn't stored.
    std::thread::sleep(std::time::Duration::from_millis(50));
    // `b` has the same sources, but another header.
    for (project, build, hits) in [("a", "one", 0), ("a", "one", 2), ("a", "two", 2), ("b", "one", 1)] {
        let dir = format!("{project}/{build}");
        let _ = std::fs::remove_dir_all(p.dir.join(&dir));
        p.ok_env(&["setup", &dir, project, "-Dbuildtype=release"], &env);
        let out = p.ok_env(&["compile", "-C", &dir], &env);
        assert_eq!((count(&out, "Compiling"), count(&out, "[CACHE]")), (2, hits), "{dir}: {out}");
        let exe = p.dir.join(&dir).join(format!("app{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(Command::new(exe).status().unwrap().code(), Some(if project == "a" { 1 } else { 2 }), "{dir}");
    }
}

/// A header that is added in front of one that was used is noticed, by the build, the cache and the store.
#[test]
fn new_header_in_front() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "new header",
        &[
            (
                "kaon.build",
                "project('p', 'c')\nexecutable('app', 'src/main.c', include_directories: include_directories('first', 'second'))\n",
            ),
            ("src/main.c", "#include <lib/value.h>\n#include <stdio.h>\nint main(void) { return V; }\n"),
            ("first/other.h", ""),
            ("second/lib/value.h", "#define V 1\n"),
        ],
    );
    let dir = |d: &str| p.dir.join(d).to_string_lossy().into_owned();
    let (cache, store) = (dir("cache"), dir("store"));
    let runs: [(&[(&str, &str)], &[&str]); 3] =
        [(&NO_CACHE, &[]), (&[("LITHIFY_DIR", &cache)], &[]), (&NO_CACHE, &["--cas-dir", &store])];
    for (env, args) in runs {
        let compile = |fresh: bool| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if fresh {
                let _ = std::fs::remove_dir_all(p.dir.join("build"));
                p.ok_env(&["setup", "build"], env);
            }
            let out = p.ok_env(&[&["compile", "-C", "build"], args].concat(), env);
            (count(&out, "Compiling"), result_of(&p))
        };
        assert_eq!(compile(true), (1, 1), "{args:?}");
        assert_eq!(compile(false), (0, 1), "{args:?}");
        p.write("first/lib/value.h", "#define V 2\n");
        assert_eq!(compile(false), (1, 2), "{args:?}");
        assert_eq!(compile(false), (0, 2), "{args:?}");
        std::fs::remove_file(p.dir.join("first/lib/value.h")).unwrap();
        assert_eq!(compile(true), (1, 1), "{args:?}");
        p.write("first/lib/value.h", "#define V 3\n");
        // From nothing, only the cache or the store could have the old one.
        assert_eq!(compile(true), (1, 3), "{args:?}");
        std::fs::remove_file(p.dir.join("first/lib/value.h")).unwrap();
        // The name of a header of the system.
        assert_eq!(compile(true), (1, 1), "{args:?}");
        p.write("first/stdio.h", "#undef V\n#define V 4\n");
        assert_eq!(compile(false), (1, 4), "{args:?}");
        std::fs::remove_file(p.dir.join("first/stdio.h")).unwrap();
    }
}

/// After an edit in a comment nothing is compiled or linked, and after one of the code it is.
#[test]
fn comment_edits() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "comment edits",
        &[
            ("kaon.build", "project('p', 'cpp', default_options: ['buildtype=release'])\nexecutable('app', 'main.cpp')\n"),
            ("main.cpp", "#include \"value.h\"\nint main() { return V; } // one\n"),
            ("value.h", "#define V 1 // one\n"),
        ],
    );
    let cache = p.dir.join("cache").to_string_lossy().into_owned();
    let env = [("LITHIFY_DIR", cache.as_str())];
    let compile = || {
        // A source that was just written isn't stored.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let out = p.ok_env(&["compile", "-C", "build"], &env);
        (count(&out, "Compiling"), count(&out, "[CACHE]"), count(&out, "Linking"))
    };
    p.ok(&["setup", "build"]);
    assert_eq!(compile(), (1, 0, 1));
    p.write("main.cpp", "#include \"value.h\"\nint main() { return V; } // it's \"another\"\n");
    assert_eq!(compile(), (1, 1, 0));
    p.write("value.h", "#define V 1 /* another */\n");
    assert_eq!(compile(), (1, 1, 0));
    p.write("value.h", "#define V 2 /* another */\n");
    assert_eq!(compile(), (1, 0, 1));
    assert_eq!(result_of(&p), 2);
}

/// A compiler that is installed again brings the same headers with other times. If they are older than a precompiled
/// header nothing makes that again, so it must still be good for what is compiled next.
#[test]
fn header_that_got_older() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "older header",
        &[
            ("kaon.build", "project('p', 'cpp')\nexecutable('app', 'main.cpp', cpp_pch: 'pch.h')\n"),
            ("pch.h", "#include \"value.h\"\n"),
            ("value.h", "#define V 1\n"),
            ("main.cpp", "int main() { return V; }\n"),
        ],
    );
    let compile = || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let out = p.ok_env(&["compile", "-C", "build"], &NO_CACHE);
        (count(&out, "Precompiling"), count(&out, "Compiling"), result_of(&p))
    };
    p.ok(&["setup", "build"]);
    assert_eq!(compile(), (1, 1, 1));
    let header = std::fs::File::options().write(true).open(p.dir.join("value.h")).unwrap();
    header.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(86400)).unwrap();
    drop(header);
    p.write("main.cpp", "int main() { return V + 1; }\n");
    assert_eq!(compile(), (0, 1, 2));
    p.write("value.h", "#define V 2\n");
    assert_eq!(compile(), (1, 1, 3));
}

/// Modules that import others, and crates that use others, come from the cache until one of them changes.
#[test]
fn cached_modules_and_crates() {
    if !can_build() {
        return;
    }
    let with_rust = has("rustc") && Command::new("rustc").args(["--print", "target-libdir", "--target", "x86_64-pc-windows-gnullvm"])
        .output().is_ok_and(|o| Path::new(String::from_utf8_lossy(&o.stdout).trim()).is_dir() || !cfg!(windows));
    let mut build = String::from(
        "project('p', 'cpp', default_options: ['cpp_std=c++20'])\n\
         executable('app', 'low.cppm', 'mid.cppm', 'main.cpp')\n",
    );
    if with_rust {
        build += "add_languages('rust')\nlow = static_library('low', 'low.rs')\nmid = static_library('mid', 'mid.rs', link_with: low)\n\
                  test('rust', executable('rust', 'main.rs', link_with: mid))\n";
    }
    let p = Project::new(
        "cached modules",
        &[
            ("kaon.build", &build),
            ("low.h", "#define LOW 1\n"),
            ("low.cppm", "module;\n#include \"low.h\"\nexport module low;\nexport inline int low() { return LOW; }\n"),
            ("mid.cppm", "export module mid;\nimport low;\nexport inline int mid() { return low(); }\n"),
            ("main.cpp", "import mid;\nint main() { return mid(); }\n"),
            ("low.rs", "pub fn low() -> &'static str { option_env!(\"KAON_TEST\").unwrap_or(\"unset\") }\n"),
            ("mid.rs", "pub fn mid() -> &'static str { low::low() }\n"),
            ("main.rs", "fn main() { println!(\"says {}\", mid::mid()); }\n"),
        ],
    );
    let cache = p.dir.join("cache").to_string_lossy().into_owned();
    let rust = usize::from(with_rust) * 2;
    let again = |value: &str, hits: usize, result: i32| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let _ = std::fs::remove_dir_all(p.dir.join("build"));
        let env = [("LITHIFY_DIR", cache.as_str()), ("KAON_TEST", value)];
        p.ok_env(&["setup", "build"], &env);
        let out = p.ok_env(&["compile", "-C", "build"], &env);
        assert_eq!((count(&out, "[CACHE]"), result_of(&p)), (hits, result), "{out}");
        if with_rust {
            let out = p.ok_env(&["test", "-C", "build", "-v"], &env);
            assert!(out.contains(&format!("says {value}")), "{out}");
        }
        assert!(p.ok_env(&["compile", "-C", "build"], &env).contains("no work to do"));
    };
    again("a", 0, 1);
    again("a", 5 + rust, 1);
    p.write("low.h", "#define LOW 2\n");
    again("a", rust, 2);
    // Another value makes another library, and the crates that use it.
    again("b", 5, 2);
    again("a", 5 + rust, 2);
}

/// Lithify and Shuriken are those in Kaon, also if a compiler is given with lithify in front of it.
#[test]
fn only_internal_tools() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "internal tools",
        &[
            ("kaon.build", "project('cached', 'c', 'cpp')\nexecutable('app', 'main.cpp', 'part.c')\n"),
            ("main.cpp", "extern \"C\" int part(void);\nint main() { return part(); }\n"),
            ("part.c", "int part(void) { return 0; }\n"),
            ("rs/kaon.build", "project('cached-rs', 'c', 'rust')\nstatic_library('one', 'one.rs')\n"),
            ("rs/one.rs", "pub fn one() -> i32 { 1 }\n"),
        ],
    );
    let cache = p.dir.join("cache").to_string_lossy().into_owned();
    // The last three did something once.
    let env = [
        ("CC", "lithify clang"),
        ("CXX", "/none/lithify clang++"),
        ("RUSTC", "lithify rustc"),
        ("LITHIFY_DIR", cache.as_str()),
        ("LITHIFY_EXTERNAL", "1"),
        ("KAON_EXTERNAL_SHURIKEN", "1"),
        ("SHURIKEN", "/none/shuriken"),
    ];
    // A source that was just written isn't stored.
    std::thread::sleep(std::time::Duration::from_millis(50));
    // Without debug information, objects don't have the path of the build folder, so that all of them share these.
    for (i, build) in ["one", "one", "two"].iter().enumerate() {
        let _ = std::fs::remove_dir_all(p.dir.join(build));
        p.ok_env(&["setup", build, "-Dbuildtype=release"], &env);
        let out = p.ok_env(&["compile", "-C", build], &env);
        assert_eq!((count(&out, "Compiling"), count(&out, "[CACHE]")), (2, if i == 0 { 0 } else { 2 }), "build {i}: {out}");
        assert!(!p.read(&format!("{build}/build.shuriken")).contains("lithify"));
    }
    if has("rustc") {
        p.ok_env(&["setup", "rs/build", "rs"], &env);
        assert!(!p.read("rs/build/build.shuriken").contains("lithify"));
    }
}

/// Profiles that are built in, those of the project, and which value counts if several are given.
#[test]
fn profiles() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "profiles",
        &[
            ("kaon.build", "project('p', 'c', default_options: ['optimization=g'])\nexecutable('app', 'main.c')\n"),
            ("main.c", "#include <assert.h>\nint main(void) { assert(0 && \"asserts are on\"); return 0; }\n"),
        ],
    );
    // The arguments of the compiler that profiles are about.
    let args_in = |build: &str| {
        let text = p.read(&format!("{build}/build.shuriken"));
        let known = |w: &&str| {
            matches!(*w, "-g" | "-DNDEBUG" | "-Oz" | "-Os") || w.starts_with("-O") || w.starts_with("-fsanitize")
        };
        let line = text.lines().find(|l| l.contains("-Winvalid-pch")).unwrap();
        line.split_whitespace().filter(known).collect::<Vec<_>>().join(" ")
    };
    let has_args = |args: &[&str], build: &str, expected: &str| {
        // `configure` sets the folder up without building.
        p.ok(&[&["configure"], args].concat());
        assert_eq!(args_in(&format!("build/{build}")), expected, "{args:?}");
    };
    has_args(&[], "default", "-Og -g");
    has_args(&["profile=debug"], "debug", "-O0 -g");
    has_args(&["profile=release"], "release", "-DNDEBUG -O3");
    has_args(&["profile=profiling"], "profiling", "-DNDEBUG -O2 -g");
    has_args(&["profile=minsize"], "minsize", "-DNDEBUG -Oz");
    has_args(&["profile=sanitize"], "sanitize", "-fsanitize=address,undefined -O1 -g");
    let out = p.ok(&["profile=release"]);
    assert_eq!(count(&out, "Compiling"), 1, "{out}");
    assert!(!out.contains("Source folder") && result_in(&p, "build/release") == Some(0), "{out}");

    // The command line counts over the profile, and that over custom.ini, also for what a build type sets.
    p.write("custom.ini", "[built-in options]\noptimization = '1'\ndebug = true\n");
    has_args(&[], "default", "-O1 -g");
    has_args(&["profile=release"], "release", "-DNDEBUG -O3");
    has_args(&["buildtype=release"], "buildtype-release", "-O3");
    has_args(&["profile=release", "buildtype=debug"], "release.buildtype-debug", "-DNDEBUG -O0 -g");
    has_args(&["profile=release", "debug=yes"], "release.debug-yes", "-DNDEBUG -O3 -g");
    std::fs::remove_file(p.dir.join("custom.ini")).unwrap();

    // One of the project starts from another, and can replace a built-in one.
    p.write("profiles/quick.ini", "[profile]\ninherits = 'release'\n\n[built-in options]\noptimization = '1'\n");
    has_args(&["profile=quick"], "quick", "-DNDEBUG -O1");
    p.write("profiles/release.ini", "[profile]\ninherits = 'release'\n[built-in options]\ndebug = true\n");
    has_args(&["profile=release"], "release", "-DNDEBUG -O3 -g");
    has_args(&["profile=quick"], "quick", "-DNDEBUG -O1 -g");
    // An edit of one that it starts from counts.
    p.write("profiles/release.ini", "[built-in options]\nbuildtype = 'release'\n");
    p.ok(&["profile=quick"]);
    assert_eq!(args_in("build/quick"), "-O1");
    let out = p.ok(&["profiles"]);
    assert!(out.contains("sanitize") && out.contains("profiles/quick.ini from release"), "{out}");

    // With a build folder of one's own, options that are given later count.
    p.ok(&["setup", "mine", "--profile", "quick"]);
    assert_eq!(args_in("mine"), "-O1");
    p.ok(&["configure", "mine", "-Doptimization=2"]);
    assert_eq!(args_in("mine"), "-O2");
    p.ok(&["configure", "mine", "-Dbuildtype=debug"]);
    assert_eq!(args_in("mine"), "-O0 -g");

    for (text, error) in [
        ("[profile]\ninherits = 'loop'\n", "the profile `loop` starts from itself"),
        ("[profile]\ninherits = 'nope'\n", "no profile `nope`: there is debug, loop, minsize"),
        ("[profile]\nbase = 'debug'\n", "[profile] only has `inherits`"),
        ("[built-in options]\noptimisation = '1'\n", "unknown option `optimisation`"),
    ] {
        p.write("profiles/loop.ini", text);
        let (ok, out) = p.kaon(&["profile=loop"], &[]);
        assert!(!ok && out.contains(error) && !p.dir.join("build/loop").exists(), "{out}");
    }
}

fn result_in(p: &Project, build: &str) -> Option<i32> {
    let exe = p.dir.join(build).join(format!("app{}", std::env::consts::EXE_SUFFIX));
    Command::new(exe).status().unwrap().code()
}

const NO_CACHE: [(&str, &str); 1] = [("KAON_NO_CACHE", "1")];

/// What the program returns that `compile` made.
fn result_of(p: &Project) -> i32 {
    let exe = p.dir.join(format!("build/app{}", std::env::consts::EXE_SUFFIX));
    Command::new(exe).status().unwrap().code().unwrap()
}

/// A second build does what is left, all of it, and nothing else.
#[test]
fn builds_again_what_changed() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "builds again",
        &[
            (
                "kaon.build",
                r#"project('again', 'c')
py = import('python').find_installation()
two = custom_target(output: ['one.h', 'two.h'], input: ['gen.py', 'value.txt'], command: [py, '@INPUT@', '@OUTPUT@'])
executable('app', 'main.c', two[0], two[1])
custom_target(output: 'same.txt', input: ['same.py', 'list.txt'], command: [py, '@INPUT@', '@OUTPUT@'], build_by_default: true)
custom_target(output: 'args.txt', command: [py, '-c', 'import sys; print("|".join(sys.argv[1:]))',
  'a&b=2', '%PATH%', '<x>', 'a;b', 'two words&', 'ñ €'], capture: true, build_by_default: true, env: {'PYTHONUTF8': '1'})
"#,
            ),
            (
                "gen.py",
                "import sys\nv = open(sys.argv[1]).read().strip()\nfor f, n in zip(sys.argv[2:], ('ONE', 'TWO')):\n  \
                 open(f, 'w').write(f'#define {n} {v}\\n')\n",
            ),
            ("same.py", "import os, sys\nif not os.path.exists(sys.argv[2]): open(sys.argv[2], 'w').write('same')\n"),
            ("value.txt", "1"),
            ("list.txt", "1"),
            ("main.c", "#include \"one.h\"\n#include \"two.h\"\n#include \"señal.h\"\nint main(void) { return ONE + TWO + H; }\n"),
            ("señal.h", "#define H 0\n"),
        ],
    );
    let compile = || p.ok_env(&["compile", "-C", "build"], &NO_CACHE);
    p.ok(&["setup", "build"]);
    compile();
    assert_eq!(result_of(&p), 2);
    assert_eq!(p.read("build/args.txt").trim(), "a&b=2|%PATH%|<x>|a;b|two words&|ñ €");
    assert!(compile().contains("no work to do"));

    // The first build after the change has all of it.
    p.write("value.txt", "2");
    compile();
    assert_eq!(result_of(&p), 4);
    p.write("señal.h", "#define H 1\n");
    compile();
    assert_eq!(result_of(&p), 5);
    // The headers are made again, but nothing changed for the program.
    p.write("value.txt", "2 ");
    let out = compile();
    assert_eq!((count(&out, "Generating"), count(&out, "Compiling")), (1, 0), "{out}");
    assert!(compile().contains("no work to do"));
    // A step may leave its output as it was.
    p.write("list.txt", "2");
    assert_eq!(count(&compile(), "Generating"), 1);
    assert!(compile().contains("no work to do"));
}

/// What a step left that failed, or was interrupted, doesn't count as made.
#[test]
fn unfinished_steps() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "unfinished",
        &[
            (
                "kaon.build",
                "project('unfinished', 'c')\npy = import('python').find_installation()\n\
                 custom_target(output: 't.txt', input: ['t.py', 'mode.txt'], command: [py, '@INPUT@', '@OUTPUT@'], build_by_default: true)\n\
                 executable('app', 'main.c')\n",
            ),
            (
                "t.py",
                "import sys, time\nmode = open(sys.argv[1]).read()\nopen(sys.argv[2], 'w').write('partial')\n\
                 if mode == 'slow': time.sleep(5)\nif mode == 'fail': sys.exit(3)\nopen(sys.argv[2], 'w').write('whole')\n",
            ),
            ("mode.txt", "fail"),
            ("main.c", "#include \"value.h\"\nint main(void) { return V; }\n"),
            ("value.h", "#define V 1\n"),
        ],
    );
    let compile = &["compile", "-C", "build"];
    p.ok(&["setup", "build"]);
    for _ in 0..2 {
        let (ok, out) = p.kaon(compile, &NO_CACHE);
        assert!(!ok && out.contains("t.txt"), "{out}");
    }

    let _ = std::fs::remove_dir_all(p.dir.join("build"));
    p.write("mode.txt", "slow");
    p.ok(&["setup", "build"]);
    let mut c = Command::new(env!("CARGO_BIN_EXE_kaon"));
    let mut c = c.args(compile).current_dir(&p.dir).envs(NO_CACHE).stdout(std::process::Stdio::null()).spawn().unwrap();
    let start = std::time::Instant::now();
    while !p.dir.join("build/t.txt").exists() || !p.dir.join("build/app.exe").exists() && !p.dir.join("build/app").exists() {
        assert!(start.elapsed().as_secs() < 5, "too slow to interrupt");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    c.kill().unwrap();
    c.wait().unwrap();
    // Only what wasn't finished is made again, and the headers of the rest are known.
    p.write("mode.txt", "well");
    let out = p.ok_env(compile, &NO_CACHE);
    assert_eq!((count(&out, "Generating"), count(&out, "Compiling")), (1, 0), "{out}");
    p.write("value.h", "#define V 2\n");
    p.ok_env(compile, &NO_CACHE);
    assert_eq!(result_of(&p), 2);
}

/// `--cas` restores what was built from the same headers only.
#[test]
fn cas_knows_headers() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "cas",
        &[
            ("kaon.build", "project('cas', 'c')\nexecutable('app', 'main.c')\n"),
            ("main.c", "#include \"value.h\"\nint main(void) { return V; }\n"),
        ],
    );
    let store = p.dir.join("store").to_string_lossy().into_owned();
    for (i, v) in [1, 2, 1].into_iter().enumerate() {
        p.write("value.h", &format!("#define V {v}\n"));
        // An input that was just written isn't stored.
        std::thread::sleep(std::time::Duration::from_millis(50));
        if i == 0 {
            p.ok(&["setup", "build"]);
        }
        let out = p.ok_env(&["compile", "-C", "build", "--cas-dir", &store], &NO_CACHE);
        assert_eq!(result_of(&p), v, "{out}");
        assert_eq!(out.contains("[CAS]"), i == 2, "{out}");
    }
}

/// A file that can't be formatted is reported, and the others are formatted.
#[test]
fn formats_the_rest() {
    let p = Project::new("fmt", &[("z.cpp", "int  a;\n")]);
    std::fs::write(p.dir.join("a.cpp"), b"// \xf1\nint  a;\n").unwrap();
    let (ok, out) = p.kaon(&["fmt", "."], &[]);
    assert!(!ok && out.contains("a.cpp"), "{out}");
    assert_eq!(p.read("z.cpp"), "int a;\n");
    assert_eq!(std::fs::read(p.dir.join("a.cpp")).unwrap(), b"// \xf1\nint  a;\n");
}

/// Renaming only writes when told to.
#[test]
fn rename_needs_apply() {
    let text = "int size; int f() { return size; }\n";
    let p = Project::new("rename", &[("sub/m.cpp", text)]);
    assert!(p.ok(&["refactor", "rename", "size", "count", "sub"]).contains("--apply"));
    assert_eq!(p.read("sub/m.cpp"), text);
    p.ok(&["refactor", "rename", "size", "count", "sub", "--apply"]);
    assert_eq!(p.read("sub/m.cpp"), text.replace("size", "count"));
    assert!(!p.kaon(&["refactor", "rename", "a", "b", "nowhere"], &[]).0);
}

#[test]
fn ide_finds_the_build_folder() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "ide",
        &[("kaon.build", "project('p', 'c')\nexecutable('app', 'm.c')\n"), ("m.c", "int main(void) { return 0; }\n")],
    );
    p.ok(&["ide"]);
    assert!(p.read("compile_commands.json").contains("m.c"));
}

/// The project is in a folder of the repository, and without an answer from git no test counts as passed.
#[test]
fn affected_tests() {
    if !can_build() || !has("git") {
        return;
    }
    let main = "int main(void) { return 0; }\n";
    let p = Project::new(
        "affected",
        &[
            ("in/kaon.build", "project('p', 'c')\ntest('ta', executable('a', 'a.c'))\ntest('tb', executable('b', 'b.c'))\n"),
            ("in/a.c", main),
            ("in/b.c", main),
        ],
    );
    let git = |args: &[&str]| {
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        assert!(Command::new("git").args(id).args(args).current_dir(&p.dir).output().unwrap().status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "x"]);
    let dir = p.dir.join("in");
    assert!(kaon(&dir, &["compile"], &[]).0);
    p.write("in/a.c", "int main(void) { return 0; } // changed\n");
    let affected = |args: &[&str]| kaon(&dir, &[&["test", "--affected", "--list"], args].concat(), &[]);
    let only_a = |out: &str| out.lines().any(|l| l == "ta") && !out.lines().any(|l| l == "tb");
    let (ok, out) = affected(&[]);
    assert!(ok && only_a(&out), "{out}");
    git(&["commit", "-qam", "y"]);
    let (ok, out) = affected(&["--since", "HEAD~1"]);
    assert!(ok && only_a(&out), "{out}");
    let (ok, out) = affected(&["--since", "nope"]);
    assert!(!ok && out.contains("can't tell which tests are affected"), "{out}");
}

/// A new import needs other arguments, so it configures again.
#[test]
fn new_module_import() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "module import",
        &[
            (
                "kaon.build",
                "project('p', 'cpp', default_options: ['cpp_std=c++20'])\n\
                 test('t', executable('app', 'two.cppm', 'main.cpp'))\n",
            ),
            ("two.cppm", "export module two;\nexport int two() { return 2; }\n"),
            ("main.cpp", "int main() { return 0; }\n"),
        ],
    );
    p.ok(&["compile"]);
    std::thread::sleep(std::time::Duration::from_millis(50));
    p.write("main.cpp", "import two;\nint main() { return two() - 2; }\n");
    p.ok(&["test"]);
    assert!(p.ok(&["compile"]).contains("no work to do"));
}

/// A program that runs while building, and gets neither the arguments of the project nor, in a cross build, its compiler.
#[test]
fn native_program() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "native program",
        &[
            (
                "kaon.build",
                r#"project('native', 'c')
add_project_arguments('-DFOR_HOST', language: 'c')
add_project_arguments('-DFOR_BUILD', language: 'c', native: true)
gen = executable('gen', 'gen.c', native: true)
h = custom_target(output: 'made.h', command: [gen, '@OUTPUT@'])
test('uses it', executable('app', 'app.c', h), args: meson.is_cross_build() ? 'cross' : 'native')
"#,
            ),
            (
                "gen.c",
                "#if defined(FOR_HOST) || defined(OF_CROSS_FILE) || !defined(FOR_BUILD)\n#error wrong arguments\n#endif\n\
                 #include <stdio.h>\nint main(int n, char **a) {\n  FILE *f = fopen(a[1], \"w\");\n  \
                 return fputs(\"#define MADE 3\\n\", f) < 0 || fclose(f);\n}\n",
            ),
            (
                "app.c",
                "#include \"made.h\"\n#include <string.h>\n#if !defined(FOR_HOST) || defined(FOR_BUILD) || MADE != 3\n\
                 #error wrong arguments\n#endif\n#ifdef OF_CROSS_FILE\n#define KIND \"cross\"\n#else\n#define KIND \"native\"\n\
                 #endif\nint main(int n, char **a) { return strcmp(a[1], KIND); }\n",
            ),
            (
                "cross.ini",
                &format!(
                    "[binaries]\nc = 'clang'\n[built-in options]\nc_args = ['-DOF_CROSS_FILE']\n[host_machine]\n\
                     system = '{}'\ncpu_family = '{arch}'\ncpu = '{arch}'\nendian = 'little'\n",
                    std::env::consts::OS,
                    arch = std::env::consts::ARCH
                ),
            ),
        ],
    );
    for args in [&["setup", "native"][..], &["setup", "cross", "--cross-file", "cross.ini"]] {
        let out = p.kaon(args, &[("CC_FOR_BUILD", "clang")]);
        assert!(out.0, "{}", out.1);
        p.ok(&["test", "-C", args[1]]);
    }
    assert!(p.read("cross/build.shuriken").contains("c_FOR_BUILD_COMPILER"));

    let text = p.read("kaon.build");
    p.write("kaon.build", &(text + "add_project_arguments('-DLATE', language: 'c')\n"));
    let (ok, out) = p.kaon(&["setup", "native"], &[]);
    assert!(!ok && out.contains("has to come before the first target"), "{out}");
}

#[test]
fn generator_and_project_deps() {
    if !has("clang") {
        return;
    }
    let kaon_bin = env!("CARGO_BIN_EXE_kaon").replace('\\', "/");
    let p = Project::new(
        "gen_and_proj_deps",
        &[
            (
                "kaon.build",
                &format!(
                    r#"project('genproj', 'c')
d = declare_dependency(compile_args: ['-DPROJ_DEP=42'])
add_project_dependencies(d, language: 'c')
prog = find_program('{kaon_bin}')
gen = generator(prog, output: '@BASENAME@.c', arguments: ['--version', '@INPUT@', '@OUTPUT@'])
srcs = gen.process('a.in', 'b.in')
executable('app', 'main.c', srcs)
"#
                ),
            ),
            ("a.in", "a\n"),
            ("b.in", "b\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    p.ok(&["setup", "build"]);
    let build = p.read("build/build.shuriken");
    assert!(build.contains("a.c") && build.contains("b.c"), "missing generated outputs in build.shuriken:\n{build}");
    assert!(build.contains("-DPROJ_DEP=42"), "missing project dep flag in build.shuriken:\n{build}");
    let cdb = p.read("build/compile_commands.json");
    assert!(cdb.starts_with('[') && cdb.trim_end().ends_with(']'), "invalid compile_commands.json:\n{cdb}");
    assert!(cdb.contains("-DPROJ_DEP=42") && cdb.contains("a.c") && cdb.contains("b.c"), "{cdb}");
}

#[test]
fn both_libraries_and_object_reuse() {
    if !has("clang") {
        return;
    }
    let p = Project::new(
        "both_libs",
        &[
            (
                "kaon.build",
                r#"project('bothlibs', 'c')
bl = both_libraries('mylib', 'a.c', 'b.c')
s = bl.get_static_lib()
d = bl.get_shared_lib()
assert(s.name() == 'mylib' and d.name() == 'mylib')
auto_b = library('autoboth', 'c.c')
executable('use_static', 'main.c', link_with: s)
executable('use_shared', 'main.c', link_with: d)
executable('use_both', 'main.c', link_with: [bl, auto_b])
"#,
            ),
            ("a.c", "int fa(void) { return 1; }\n"),
            ("b.c", "int fb(void) { return 2; }\n"),
            ("c.c", "int fc(void) { return 3; }\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    p.ok(&["setup", "build", "-Ddefault_library=both"]);
    let build = p.read("build/build.shuriken");
    assert!(build.contains("libmylib.a"), "missing static mylib:\n{build}");
    assert!(build.contains("mylib.dll") || build.contains("libmylib.so") || build.contains("libmylib.dylib"), "missing shared mylib:\n{build}");
    assert!(build.contains("libautoboth.a"), "missing static autoboth:\n{build}");
    assert!(build.contains("autoboth.dll") || build.contains("libautoboth.so") || build.contains("libautoboth.dylib"), "missing shared autoboth:\n{build}");
    let a_compiles = build.lines().filter(|l| l.contains(": c_COMPILER ") && l.contains("a.c")).count();
    let b_compiles = build.lines().filter(|l| l.contains(": c_COMPILER ") && l.contains("b.c")).count();
    assert_eq!(a_compiles, 1, "expected 1 compile edge for a.c (shared objects), got {a_compiles}:\n{build}");
    assert_eq!(b_compiles, 1, "expected 1 compile edge for b.c (shared objects), got {b_compiles}:\n{build}");
}

/// Targets can be given by their name in the build file, not only by their output.
#[test]
fn targets_by_name() {
    if !can_build() {
        return;
    }
    let p = Project::new(
        "targets by name",
        &[
            (
                "kaon.build",
                "project('names', 'c')\nexecutable('app', 'main.c')\nboth_libraries('twice', 'lib.c')\n\
                 custom_target('text', output: 'text.txt', input: 'lib.c', command: [find_program('python3', 'python'),\n  \
                 '-c', 'import shutil, sys; shutil.copy(*sys.argv[1:])', '@INPUT@', '@OUTPUT@'])\nsubdir('sub')\n",
            ),
            ("sub/kaon.build", "executable('inner', '../main.c')\nexecutable('app', '../main.c')\n"),
            ("lib.c", "int lib(void) { return 1; }\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    let dir = p.dir.join("build/default");
    let exe = |name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(count(&p.ok(&["inner"]), "Linking"), 1);
    assert!(exe("sub/inner").exists() && !exe("app").exists());
    p.ok(&["text"]);
    assert!(dir.join("text.txt").exists() && !exe("sub/app").exists());
    p.ok(&["sub/app"]);
    assert!(exe("sub/app").exists() && !exe("app").exists());
    assert!(p.ok(&["inner", "sub/inner"]).contains("no work to do"));

    let (ok, out) = p.kaon(&["twice"], &[]);
    assert!(!ok && out.contains("`twice` can be several targets: ") && out.contains("libtwice.a"), "{out}");
    let (ok, out) = p.kaon(&["nothing"], &[]);
    assert!(!ok && out.contains("unknown target `nothing`"), "{out}");

    p.ok(&["sub/inner", "--save", "one"]);
    let saved = p.dir.join("build/saved/one/sub");
    assert!(saved.join(exe("inner").file_name().unwrap()).exists() && !saved.join(exe("app").file_name().unwrap()).exists());
}

#[test]
fn unity_builds() {
    if !has("clang") {
        return;
    }
    let p = Project::new(
        "unity_builds",
        &[
            (
                "kaon.build",
                r#"project('unitytest', 'c')
sub = subproject('sub')
executable('app', 's1.c', 's2.c', 's3.c', 's4.c', 's5.c')
"#,
            ),
            ("s1.c", "int f1(void) { return 1; }\n"),
            ("s2.c", "int f2(void) { return 2; }\n"),
            ("s3.c", "int f3(void) { return 3; }\n"),
            ("s4.c", "int f4(void) { return 4; }\n"),
            ("s5.c", "int main(void) { return 0; }\n"),
            ("subprojects/sub/kaon.build", "project('sub', 'c')\nstatic_library('sublib', 'u1.c', 'u2.c', 'u3.c')\n"),
            ("subprojects/sub/u1.c", "int u1(void) { return 1; }\n"),
            ("subprojects/sub/u2.c", "int u2(void) { return 2; }\n"),
            ("subprojects/sub/u3.c", "int u3(void) { return 3; }\n"),
        ],
    );
    p.ok(&["setup", "build_on", "-Dunity=on", "-Dunity_size=2"]);
    let build_on = p.read("build_on/build.shuriken");
    assert!(build_on.contains("app-unity0.c") && build_on.contains("app-unity1.c"), "{build_on}");
    assert!(!build_on.lines().any(|l| l.contains(": c_COMPILER ") && l.contains("s1.c")), "individual s1.c should not be compiled directly:\n{build_on}");

    p.ok(&["setup", "build_sub", "-Dunity=subprojects", "-Dunity_size=2"]);
    let build_sub = p.read("build_sub/build.shuriken");
    assert!(build_sub.lines().any(|l| l.contains(": c_COMPILER ") && l.contains("s1.c")), "root app should not be unified under unity=subprojects:\n{build_sub}");
    assert!(build_sub.contains("sublib-unity0.c"), "subproject should be unified under unity=subprojects:\n{build_sub}");
}

#[test]
fn introspect_graph_and_analyze() {
    if !has("clang") {
        return;
    }
    let kaon_bin = env!("CARGO_BIN_EXE_kaon").replace('\\', "/");
    let p = Project::new(
        "introspect_graph_analyze",
        &[
            (
                "kaon.build",
                &format!(
                    r#"project('intel', 'c', version: '2.5.0')
prog = find_program('{kaon_bin}')
hdr = custom_target('gen_hdr', output: 'gen.h', command: [prog, '--version'])
core = static_library('core', 'c1.c', 'c2.c', 'c3.c', 'c4.c', hdr)
mid = static_library('mid', 'm1.c', hdr, link_with: core)
app = executable('app', 'main.c', hdr, link_with: mid)
tool = executable('unused_tool', 'tool.c', build_by_default: false)
test('t_ok', prog, args: ['--version'])
benchmark('b_fast', prog, args: ['--version'])
"#
                ),
            ),
            ("c1.c", "int c1(void) { return 1; }\n"),
            ("c2.c", "int c2(void) { return 2; }\n"),
            ("c3.c", "int c3(void) { return 3; }\n"),
            ("c4.c", "int c4(void) { return 4; }\n"),
            ("m1.c", "int m1(void) { return 1; }\n"),
            ("main.c", "int main(void) { return 0; }\n"),
            ("tool.c", "int main(void) { return 0; }\n"),
        ],
    );
    p.ok(&["setup", "build"]);

    let pi = p.ok(&["introspect", "build", "--projectinfo"]);
    assert!(pi.contains("\"descriptive_name\": \"intel\"") && pi.contains("\"version\": \"2.5.0\""), "{pi}");
    let tgts = p.ok(&["introspect", "build", "--targets"]);
    assert!(tgts.contains("\"name\": \"core\"") && tgts.contains("\"name\": \"app\""), "{tgts}");
    let opts = p.ok(&["introspect", "build", "--buildoptions"]);
    assert!(opts.contains("\"name\": \"unity\"") && opts.contains("\"name\": \"buildtype\""), "{opts}");
    let tests = p.ok(&["introspect", "build", "--tests"]);
    assert!(tests.contains("\"name\": \"t_ok\"") && !tests.contains("\"name\": \"b_fast\""), "{tests}");
    let benches = p.ok(&["introspect", "build", "--benchmarks"]);
    assert!(benches.contains("\"name\": \"b_fast\"") && !benches.contains("\"name\": \"t_ok\""), "{benches}");
    let all = p.ok(&["introspect", "build", "--all"]);
    assert!(all.contains("\"compilers\"") && all.contains("\"buildsystem_files\""), "{all}");

    let dot = p.ok(&["graph", "build", "--format", "dot"]);
    assert!(dot.contains("digraph kaon") && dot.contains("->"), "{dot}");
    let mmd = p.ok(&["graph", "build", "--format", "mermaid"]);
    assert!(mmd.contains("flowchart LR") && mmd.contains("-->"), "{mmd}");
    let gjson = p.ok(&["graph", "build", "--format", "json", "--target", "mid"]);
    assert!(gjson.contains("\"name\": \"mid\"") && gjson.contains("\"name\": \"core\"") && !gjson.contains("\"name\": \"unused_tool\""), "{gjson}");

    let report = p.ok(&["analyze", "build"]);
    assert!(report.contains("Critical path") && report.contains("app") && report.contains("unused_tool"), "{report}");
    let ajson = p.ok(&["analyze", "build", "--json"]);
    assert!(ajson.contains("\"critical_path\"") && ajson.contains("\"header_bottlenecks\"") && ajson.contains("\"unity_estimate\""), "{ajson}");
}

#[test]
fn test_runner_setups_benchmarks_and_reports() {
    let kaon_bin = env!("CARGO_BIN_EXE_kaon").replace('\\', "/");
    let p = Project::new(
        "runner_nextgen",
        &[
            (
                "kaon.build",
                &format!(
                    r#"project('runnertest')
prog = find_program('{kaon_bin}')
add_test_setup('fast', env: {{'KAON_SETUP_CHECK': 'yes'}}, exclude_suites: ['slow'], timeout_multiplier: 2)
test('unit_ok', prog, args: ['--version'], suite: 'unit')
test('slow_one', prog, args: ['--version'], suite: 'slow')
test('bad_flag', prog, args: ['--nonexistent-flag-xyz'], should_fail: true, suite: 'unit')
benchmark('bench_ver', prog, args: ['--version'], suite: 'perf')
"#
                ),
            ),
        ],
    );
    p.ok(&["setup", "build"]);

    let junit_path = p.dir.join("build/junit.xml");
    let junit_str = junit_path.to_str().unwrap();
    let json_out = p.ok(&["test", "-C", "build", "--no-rebuild", "--setup", "fast", "--repeat", "2", "--junit", junit_str, "--json"]);
    assert!(json_out.contains("\"ok\": 4") && json_out.contains("\"failed\": 0"), "{json_out}");
    assert!(!json_out.contains("slow_one"), "slow_one should be excluded by setup fast:\n{json_out}");
    let xml = p.read("build/junit.xml");
    assert!(xml.contains("<testsuite") && xml.contains("unit_ok") && xml.contains("bad_flag"), "{xml}");

    let bench_out = p.ok(&["test", "-C", "build", "--no-rebuild", "--benchmark", "--json"]);
    assert!(bench_out.contains("bench_ver") && bench_out.contains("\"ok\": 1") && !bench_out.contains("unit_ok"), "{bench_out}");
}

#[test]
fn pkgconfig_diff_doctor_and_clean() {
    if !has("clang") {
        return;
    }
    let kaon_bin = env!("CARGO_BIN_EXE_kaon").replace('\\', "/");
    let p = Project::new(
        "pkg_diff_doctor_clean",
        &[
            (
                "kaon.build",
                &format!(
                    r#"project('wave4', 'c', version: '3.1.4')
lib = static_library('w4', 'a.c', 'b.c')
pkg = import('pkgconfig')
pkg.generate(lib, description: 'Wave 4 lib', subdirs: ['w4'], extra_cflags: ['-DW4_API'], variables: {{'mode': 'fast'}})
exe = executable('app', 'main.c', link_with: lib)
prog = find_program('{kaon_bin}')
test('dup_test', prog, args: ['--version'])
test('dup_test', prog, args: ['--version'])
"#
                ),
            ),
            ("a.c", "int fa(void) { return 1; }\n"),
            ("b.c", "int fb(void) { return 2; }\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    p.ok(&["setup", "build_dbg", "-Dbuildtype=debug", "-Dunity=on", "-Dunity_size=1"]);
    p.ok(&["setup", "build_rel", "-Dbuildtype=release", "-Dunity=off"]);

    // 1. pkgconfig .pc + uninstalled .pc
    let pc = p.read("build_dbg/meson-private/w4.pc");
    assert!(pc.contains("Name: w4") && pc.contains("Version: 3.1.4") && pc.contains("-lw4") && pc.contains("-DW4_API") && pc.contains("mode=fast"), "{pc}");
    let uninst = p.read("build_dbg/kaon-uninstalled/w4-uninstalled.pc");
    assert!(uninst.contains("srcdir=") && uninst.contains("Name: w4"), "{uninst}");

    // 2. kaon diff
    let diff_txt = p.ok(&["diff", "build_dbg", "build_rel"]);
    assert!(diff_txt.contains("buildtype") && diff_txt.contains("unity"), "{diff_txt}");
    let diff_json = p.ok(&["diff", "build_dbg", "build_rel", "--json"]);
    assert!(diff_json.contains("\"identical\": false") && diff_json.contains("\"buildtype\""), "{diff_json}");

    // 3. kaon doctor catches unity=on with unity_size=1 AND duplicate test name
    let doc_json = p.ok(&["doctor", "build_dbg", "--json"]);
    assert!(doc_json.contains("unity_size=1") && doc_json.contains("duplicate test name"), "{doc_json}");
    let (ok_strict, strict_out) = p.kaon(&["doctor", "build_dbg", "--strict"], &[]);
    assert!(!ok_strict && strict_out.contains("WARN"), "expected --strict to fail on warnings:\n{strict_out}");

    // 4. kaon clean (--dry-run + actual clean)
    // Simulate a built artifact + object dir
    p.write("build_dbg/libw4.a", "fake archive");
    let dry = p.ok(&["clean", "build_dbg", "--dry-run"]);
    assert!(dry.contains("Would remove") && dry.contains("libw4.a"), "{dry}");
    assert!(p.dir.join("build_dbg/libw4.a").exists());
    let cleaned = p.ok(&["clean", "build_dbg"]);
    assert!(cleaned.contains("Cleaned"), "{cleaned}");
    assert!(!p.dir.join("build_dbg/libw4.a").exists());
}

#[test]
fn compiler_introspection_and_watch() {
    if !has("clang") {
        return;
    }
    let p = Project::new(
        "comp_introspect_watch",
        &[
            (
                "kaon.build",
                r#"project('wave5', 'c')
cc = meson.get_compiler('c')
assert(cc.sizeof('int') == 4)
assert(cc.sizeof('struct Big', prefix: 'struct Big { char data[300]; };') == 300)
assert(cc.alignment('double') >= 4)
assert(cc.compute_int('100 + 23', low: 0, high: 200, guess: 123) == 123)
assert(cc.compute_int('7 * 9', low: 0, high: 100) == 63)
assert(cc.has_members('struct Pair', 'x', 'y', prefix: 'struct Pair { int x; int y; };'))
assert(not cc.has_members('struct Pair', 'x', 'z', prefix: 'struct Pair { int x; int y; };'))
assert(cc.has_function_attribute('unused'))
assert(cc.get_supported_function_attributes(['unused', 'kaon_no_such_attr']) == ['unused'])
executable('app', 'main.c')
"#,
            ),
            ("main.c", "int main(void) { return 0; }\n"),
        ],
    );
    p.ok(&["setup", "build"]);
    let w = p.ok(&["watch", "build", "--once", "--test", "--interval", "50"]);
    assert!(w.contains("Watching") && w.contains("buildsystem file") && w.contains("source file"), "{w}");
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let name = e.file_name();
        // Meson's projects, under the names that Kaon reads.
        let to = to.join(match name.to_str() {
            Some("meson.build") => "kaon.build".as_ref(),
            Some("meson.options" | "meson_options.txt") => "kaon.options".as_ref(),
            _ => name.as_os_str(),
        });
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

/// Meson's own test projects, as far as Kaon supports what they use: `cargo test --release -- --ignored`. The list has
/// those that worked on Windows. After making more of them work, set KAON_UPDATE to write it again.
#[test]
#[ignore = "takes a minute or two"]
fn meson_projects() {
    // On other systems, these get to something that Kaon doesn't have.
    meson_tests("meson", &["26 find program", "211 dependency get_variable method", "293 link early args"]);
}

#[test]
#[ignore = "takes a minute, and needs Rust for the C compiler that is used"]
fn meson_rust_projects() {
    meson_tests("meson-rust", &[]);
}

fn meson_tests(set: &str, only_windows: &[&str]) {
    if !can_build() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let list_file = root.join(format!("{set}-passing.txt"));
    let list = std::fs::read_to_string(&list_file).unwrap_or_default();
    let passing: Vec<&str> = list.lines().filter(|n| cfg!(windows) || !only_windows.contains(n)).collect();
    let mut names: Vec<String> = std::fs::read_dir(root.join(set))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| passing.contains(&n.as_str()) || std::env::var("KAON_UPDATE").is_ok())
        .collect();
    names.sort_by_key(|n| (n.split(' ').next().and_then(|n| n.parse::<u32>().ok()), n.clone()));
    let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join(set);
    let _ = std::fs::remove_dir_all(&work);
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(n) = names.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let dir = work.join(n);
                    copy(&root.join(set).join(n), &dir);
                    let steps = [&["setup", "build"][..], &["test", "-C", "build", "-j", "2"]];
                    let failed = steps.iter().find_map(|a| {
                        let (ok, out) = kaon(&dir, a, &[]);
                        (!ok).then(|| format!("{n}: {}\n{out}", a[0]))
                    });
                    results.lock().unwrap().push((n.clone(), failed));
                }
            });
        }
    });
    let results = results.into_inner().unwrap();
    if std::env::var("KAON_UPDATE").is_ok() {
        let ok: Vec<&String> = names.iter().filter(|n| results.iter().any(|(m, f)| m == *n && f.is_none())).collect();
        let text: String = ok.iter().map(|n| format!("{n}\n")).collect();
        std::fs::write(&list_file, text).unwrap();
        println!("{} of {} projects work", ok.len(), names.len());
        return;
    }
    // Some don't want to run with what is installed here.
    let (skipped, failed): (Vec<String>, Vec<String>) =
        results.into_iter().filter_map(|(_, f)| f).partition(|f| f.contains("MESON_SKIP_TEST"));
    skipped.iter().for_each(|s| println!("skipped {s}"));
    assert!(failed.is_empty(), "{} of {} projects failed:\n\n{}", failed.len(), names.len(), failed.join("\n\n"));
}
