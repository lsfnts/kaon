# Kaon

Kaon is a single-binary, zero-dependency Rust 2024 meta-build system, native Shuriken-in-Rust build executor,
embedded Lithify compiler cache, polyglot C/C++/build formatter, and built-in C/C++ & build LSP
for C, C++, Objective-C/C++, and Rust projects. Projects are described in `kaon.build`, in the language of Meson 1.13.1.
It needs no Python, no external `ninja` or `shuriken`, no external `lithify`, no `clang-format`, and no `clangd`.

```
cd my-project
kaon                        # sets up build/default if needed, and builds in-process
kaon profile=release        # in build/release, next to the other
kaon test --affected        # builds, and runs only tests impacted by local edits
kaon -c                     # removes what was built
```

With build folders of your own:

```
kaon setup build -Dunity=smart   # reads kaon.build, writes build.shuriken + .kaon_graph
kaon compile -C build --cas      # native Rust executor: .kaon_graph, CAS, early cutoff, --trace
kaon test -C build --affected    # transitive depfile test selection (+ --since, --junit, --json)
kaon configure build -Doption=value
kaon introspect build --targets
kaon graph build --format mermaid
kaon analyze build               # critical path, .kaon_log timings, header parse-cost hotspots
kaon diff build_a build_b        # structural build configuration diff
kaon doctor build --hygiene --repro  # static, depfile hygiene, and reproducibility auditor
kaon clean build                 # remove built artifacts and object folders
kaon watch build --test          # native OS-event watcher (ReadDirectoryChangesW / inotify)
kaon ide -C build                # sync compile_commands.json & rust-project.json to project root
kaon cache [stats|explain|gc|clear|-- CMD] # built-in zero-spawn Lithify compiler cache
kaon fmt [--check] [--build-only] [--no-sort-includes] [PATH...] # C/C++/ObjC + build formatter; editors and it also heed `SortIncludes: Never` in .clang-format
kaon lsif [SOURCE_DIR] [-o dump.lsif]    # LSIF 0.6.0 code-intelligence index emitter
kaon lsp [--listen ADDR | --daemon]      # LSP 3.18 C/C++ & build server (single-process multi-client)
```

For C++ code intelligence, architecture analysis, benchmarks, and toolchains:

```
kaon index [SOURCE_DIR] [--stats]          # builds the persisted index of symbols, trigrams, includes & modules
kaon query <symbols|references|callgraph|includers|modules|search> [ARG]  # symbol, graph & trigram-indexed text search
kaon inspect architecture [DIR]            # Tarjan SCC include-cycle & transitive header blast-radius analysis
kaon inspect critical-path BUILD_DIR       # exact Forward/Backward CPM critical-path & slack analysis
kaon inspect <KIND> FILE [LINE:COL]        # layout, hotpath, includes, remarks, time, analyze, sema, hover, symbols...
kaon refactor rename OLD NEW [SOURCE_DIR]  # shows edits; --apply writes them (also extract-var/fn, inline-var, gen-def...)
kaon lint                                  # clang-tidy over the project (requires clang-tidy)
kaon modularize HEADER [--module NAME]     # wraps a header in a C++ module
kaon command FILE                          # the compile command that a file is read with
kaon scan [SOURCE_DIR]                     # C++20/23 modules and topological build wave order
kaon bench [--json]                        # live SIMD, FastCDC, KCAS v3, TrigramIndex & Tarjan SCC benchmarks
kaon toolchain info                        # the Clang/LLVM tools that were found
kaon toolchain xclang --target TRIPLE [--ndk DIR] [--sysroot DIR] [--android-api N] [-o FILE]  # writes a cross file, native file (--native) or profile (--inherits)
```

`toolchain xclang` takes its tools from `--tree DIR`, `$XCLANG_ROOT`, `$KAON_LLVM_DIR` or `~/.local/xclang`. For Android targets (`*-linux-android*`, defaulting to API 29 when omitted), it also resolves the Android NDK sysroot and `libc++_static` runtime from `--ndk`, `--sysroot`, `$ANDROID_NDK_HOME`, `$ANDROID_NDK_ROOT`, `$NDK_HOME`, or the newest installed NDK under `$ANDROID_HOME/ndk/` or `$ANDROID_SDK_ROOT/ndk/`.

Native builds of C, C++, Objective-C and Objective-C++ use xclang by default if it is in one of these folders (without
`--tree`), along with its `llvm-ar` and `llvm-windres`. A native file or `CC`, `CXX`, `OBJC` and `OBJCXX` choose another
compiler. Without xclang, Kaon looks for GCC and then Clang in `PATH`. More of what xclang has:

- **Other targets without a cross file.** `kaon b_target=aarch64-unknown-linux-musl` builds C, C++, Objective-C and Rust
  for any of its targets, which `kaon toolchain info` lists. `rustup target add` gets Rust's libraries, and `xclang sdk
  fetch` those of Apple and Microsoft, whose licenses you have to accept: Kaon says what is missing. A project can't set
  this option for itself.
- **Android + NDK cross files.** `kaon toolchain xclang --target aarch64-linux-android --android-api 29 -o android-arm64.ini`
  emits a ready-to-use cross file (`[host_machine] system = 'android'`) wired to xclang + the discovered Android NDK sysroot
  for `aarch64`, `armv7a`, `x86_64`, or `i686`.
- **`import std` and `import std.compat`**, with `cpp_std` of C++20 or later. Kaon builds these modules once for all
  targets with the same settings. This works with any Clang whose C++ library has a module manifest. After adding the first
  such import to a target without modules, configure again.
- **AddressSanitizer in the C++ library.** `b_sanitize=address` links with xclang's own build of it, which also finds
  reading past the end of a string or vector that has more memory. Tests find the DLL that this needs on Windows.
- **Fast link-time optimization.** `b_lto=true` is ThinLTO, with a cache for what didn't change. `b_lto_mode=full` is the
  other kind.
- **Debug symbols of their own.** `b_symbols=true` writes a small `.gsym` next to each program and shared library, and for
  macOS a `.dSYM`. With Microsoft's ABI there is a `.pdb` anyway.

`kaon --help` lists all commands and options. Set `LITHIFY_DISABLE=1` or `KAON_NO_CACHE=1` to bypass the embedded compiler cache.

## Differences from Meson

- **Its own files.** Only `kaon.build` and `kaon.options` are read, not `meson.build` and `meson.options`.
- **Zero external dependencies.** Built purely on the Rust standard library — custom RFC 8259 SIMD JSON parser/writer,
  pure-Rust FIPS 180-4 SHA-1, and cascading AVX-512/AVX2/SSE4.2/NEON string kernels.
- **Faster.** Compiler probes run in parallel, results are shared across build folders, argument deduplication is O(1),
  and `compile_commands.json` streams directly without building a DOM.
- **Built-in build intelligence.** `kaon introspect`, `kaon graph` (DOT, Mermaid, JSON), `kaon analyze` (longest-chain
  critical path, generated-header fan-out bottlenecks, unity build savings estimate, and unreferenced targets),
  `kaon diff` (instant structural diff of two build directories), `kaon doctor` (static build hygiene auditor), and
  `kaon clean`.
- **`depend_env`** in `custom_target()`: names of environment variables that the command uses. It runs again when one of
  them changes. Meson doesn't know this argument.
- **Stale libraries:** on Windows, a library loses the objects of sources that were removed from it.
- **An argument that Kaon doesn't know is an error,** not a warning, as ignoring it would build something else. Only
  installing is skipped with a warning, as the build is the same without it.
- **A smaller build file.** What all sources of a target have in common is written once: 1.9 MB instead of 19 MB for
  Godot Substrate, which Shuriken reads on every build.

## kaon.build

A project has `kaon.build`, and `kaon.options` if it has options of its own. The language started as Meson's, and may go
its own way.

```meson
project('demo', 'cpp', version: '1.0', kaon_version: '>=0.1', default_options: ['cpp_std=c++23'])
executable('demo', 'main.cpp', cpp_args: '-DVERSION="@0@"'.format(kaon.project_version()))
```

- `kaon` has all that `meson` has. `kaon.version()` is the version of Kaon, and `kaon_version` in `project()` asks for one.
- A project of Meson has to have its files renamed, those of its subprojects too. It can keep both sets, to be built
  with either.

## Building from the project's folder

This works as with SCons: there is no step to set anything up, and what you don't give isn't changed by an earlier build.

- `kaon name=value` sets options, of the project or built-in ones. `yes` and `no` work for booleans and features.
- Each set of options has its own folder in `build/`, so going back and forth doesn't build everything again.
- `custom.ini` next to the build file has your own defaults, for all builds. `profile=NAME` adds a [profile](#profiles).
  The command line counts over the profile, and that over `custom.ini`. A `buildtype` also counts over the `debug` and
  `optimization` of what comes before it. The files are [machine files](https://mesonbuild.com/Machine-files.html), so they can name compilers as well:

  ```ini
  [project options]
  tests = 'enabled'

  [built-in options]
  buildtype = 'debugoptimized'
  ```
- `test`, `watch`, `clean`, `graph`, `doctor` and so on take the same options, to say which build they are about.
- `kaon TARGET` builds only that: a file (`sub/app.exe`), or the name in the build file (`app`, or `sub/app` if there are
  several).
- Folders inside of the project work too. `-C FOLDER`, or being in a build folder, uses that one. Cross builds need
  `kaon setup --cross-file`.

### Profiles

A profile is a set of options with a name. `kaon profiles` lists them. These are built in:

| Profile | Options | For |
|---|---|---|
| `debug` | `buildtype=debug` | finding mistakes |
| `release` | `buildtype=release b_ndebug=true` | users. `buildtype=release` alone keeps asserts, as in Meson |
| `profiling` | `buildtype=debugoptimized b_ndebug=true` | profilers: optimized, with debug information |
| `minsize` | `buildtype=minsize debug=false b_ndebug=true` | small programs |
| `sanitize` | `buildtype=debug optimization=1 b_sanitize=address,undefined b_lundef=false` | wrong use of memory and undefined behaviour. The compiler has to come with these sanitizers |

A project has its own in `profiles/NAME.ini`, which can start from another one. One with the name of a built-in profile
replaces it, and can still start from it:

```ini
[profile]
inherits = 'release'

[built-in options]
b_lto = true
```

`kaon setup --profile NAME BUILD_FOLDER` uses one for a build folder of your own. Options that the folder was given with
`-D` count more. `--wipe` forgets those.

### Comparing with other versions

To benchmark a new algorithm against the old one, keep the programs of both:

```
kaon profile=release --save before      # what is there now, in build/saved/before
kaon profile=release --rev HEAD~3       # an older commit, in build/saved/COMMIT
kaon profile=release --rev v1.2 --save old app.exe   # only one program, in build/saved/old
kaon profile=release --save D:/bench/new             # anything with a / is a path
kaon test --benchmark --rev v1.2        # the benchmarks of the project itself, as they were then
```

- `--rev` takes any commit, branch or tag, and doesn't touch the checkout or the index: uncommitted work stays as it is.
  The files are in `build/commits`, each with its own build folders, so building one again is quick. That folder can be
  removed at any time.
- Options, profiles and `custom.ini` are those of today, so that only the code differs.
- Submodules are taken at the commit that belongs to the version, if they are checked out. Subprojects that git doesn't
  know, such as downloaded ones, are used as they are now.
- Programs and shared libraries are saved, in the same places as in the build folder. On Windows, the libraries are
  also next to each program. Other files that the programs read aren't copied. Saving under a name again replaces it.

## Embedded Lithify compiler cache

Kaon embeds Lithify directly in-process inside its native build executor (`src/lithify.rs`), eliminating wrapper process
spawns and sharing an L0 RAM header-hash table across all parallel build workers. C, C++ and Objective-C objects are
stored compressed (`KCAS`) and used again if the command, the compiler, the source and all headers are the same. Edits
in comments don't count with Clang and GCC, unless they move code to another line or column, or get into the object or
into warnings: debug information of DWARF 5, for example, can have checksums of the source. C++ modules are cached with
Clang, and Rust libraries (`rlib`) unless they use procedural macros or have C libraries linked into them. What can't be
tracked in full, such as header units and coverage, is always compiled, and nothing that is linked is cached.
Inspect or manage the cache with `kaon cache stats`, `kaon cache explain <cmd>`, `kaon cache gc`, or `kaon cache clear`.
Set `LITHIFY_DISABLE=1` or `KAON_NO_CACHE=1` to bypass it: Kaon then uses sccache or ccache if one is in `PATH`. An external
`lithify` or `shuriken` is never used, and a `lithify` in front of a compiler, as in `CC='lithify clang'`, is left out.

## What it has

- Languages: C, C++, Objective-C and Objective-C++, assembly in these, and Rust.
- Compilers: Clang and GCC, natively and with cross files, and through ccache, sccache and kache. For Rust, rustc
  with the target that fits the C compiler: with MinGW, that is `*-pc-windows-gnullvm` or `-gnu`, which has to be installed.
- Rust: programs, all kinds of libraries, procedural macros, unit tests, linking with C and C++ in both directions, and
  `rust-project.json` for rust-analyzer. Crates from Cargo and `bindgen` aren't supported.
- Programs, static, shared, and `both_libraries()` (with zero double-compilation object reuse), unity builds
  (`-Dunity=on|off|subprojects`, `-Dunity_size=N`), precompiled headers, `generator()`, `custom_target()`,
  `add_project_dependencies()`, `test()`, `benchmark()`, `add_test_setup()`, subprojects that are already there, and
  dependencies from pkg-config, `find_library()`, `threads` and the Vulkan SDK.
- Modules: `fs`, `pkgconfig` (`generate()`), `python` (only to find Python), `rust` (only `test()` and
  `proc_macro()`) and `windows` (only `compile_resources()`).

What it doesn't have: installing, MSVC, Fortran, D, Java, C#, Vala, Swift and Cython, downloading subprojects, CMake
dependencies and subprojects, coverage, and the other modules and backends. Apart from installing, these stop with an
error that says so.

## Installing

On Arch Linux, `./install.sh` builds and installs Kaon as a native `pacman` package (`kaon-git`, via `packaging/arch/PKGBUILD`), and on other Linux distros it installs to `~/.local/bin/kaon`:

```sh
./install.sh              # build & install via pacman on Arch (or ~/.local/bin/kaon elsewhere)
./install.sh --build-only # Arch: build .pkg.tar.zst without installing
sudo pacman -R kaon-git   # Arch: uninstall cleanly
```

## Working on it

```
cargo build --release
cargo test --release --bins           # unit tests + fuzz smoke (needs clang in PATH for some tests)
cargo test --release --bins beyond_sota_fuzz_suite -- --ignored --nocapture  # 8-bucket evolutionary/differential fuzz suite
cargo test --release -- --ignored     # also Meson's own test projects, renamed, as far as Kaon supports them
./target/release/kaon bench           # live hardware benchmark (SIMD, FastCDC, KCAS v3, TrigramIndex, Tarjan SCC)
```

`tools/compare.py` compares what Meson and Kaon write for the same project, step by step. That is how to check a change:
give the project the files of both, set it up with the same options, and run `tools/compare.py MESON_FOLDER KAON_FOLDER`.

| File | |
|---|---|
| `src/project.rs` | finds the build folder for a command given in the project's folder |
| `src/progress.rs` | zero-overhead, 4 Hz rate-limited TTY & OSC 9;4 progress tracker (`KAON_NO_PROGRESS=1` to disable) |
| `src/versions.rs` | `--rev` and `--save`: programs of other versions, to compare with |
| `src/profile.rs` | build profiles: the built-in ones, and what those of a project start from |
| `src/parse.rs` | the language: words, expressions, statements |
| `src/interp.rs` | runs it: variables, operators, methods of values |
| `src/funcs.rs` | functions such as `executable()`, methods of compilers, modules |
| `src/toolchain.rs` | finds compilers, runs checks, atomic merge-safe global probe cache |
| `src/rustc.rs` | the same for Rust |
| `src/backend.rs` | writes `build.shuriken`, `compile_commands.json`, C++20/23 BMIs, `-Dunity=smart` |
| `src/backend/rust.rs` | the Rust part of that |
| `src/cpp_modules.rs` | C++20/23 module scanner, topological BMI graph, and parallel wave planner |
| `src/exec.rs` | native in-process Shuriken build executor (`.kaon_graph`, `.kaon_log`, `.kaon_deps`, `parallel_prestat`, exact CPM critical-path/slack, early cutoff, `--trace`, `--mem-limit`) |
| `src/cas.rs` | KCAS v3 dual-engine codecs (`KAON-LZ` wild-copy + `KAON-DEEP` branchless 8-way rANS), 4×-unrolled FastCDC sub-file chunking/dedup, and zero-spawn persistent work-stealing pool |
| `src/watch_os.rs` | zero-dependency native OS file watcher (`ReadDirectoryChangesW` / `inotify`) |
| `src/introspect.rs` | `introspect`, `graph`, `analyze` (PGBO telemetry), `diff`, `doctor` (`--hygiene`, `--repro`), `clean` |
| `src/fmt.rs` | zero-config Knuth–Plass DP / reflow / include-sort formatter for C, C++, Objective-C, `kaon.build` and `kaon.options` |
| `src/clang_sema.rs` | KCAS-cached Clang Sema AST, `constexpr`, ABI layout, include costs, `-O2` remarks, `-ftime-trace`, and `--analyze` |
| `src/cpp_index.rs` | persisted symbol/include/module index, KCAS-cached parallel `TrigramIndex`, and Tarjan SCC include-architecture analyzer |
| `src/ide_cli.rs` | `index`, `query`, `refactor`, `lint`, `modularize`, `inspect`, `command`, `scan`, `bench` |
| `src/refactor.rs` | universal C++23 refactorings, speculative Clang verification, and hot-path/`noexcept` auditor |
| `src/xclang.rs` | `toolchain`: native files, cross files (including Android + NDK auto-discovery) and profiles for Clang/LLVM trees |
| `src/lsp.rs` | built-in stdio/TCP JSON-RPC 2.0 LSP 3.18 Language Server (`kaon lsp`) |
| `src/worker.rs` | checks files for the language server in the background, and stops when there is an edit |
| `src/live.rs` | live diagnostics with Clang or GCC: compiles headers once, reads unsaved editor buffers, and streams Clang AST |
| `src/json.rs` | zero-dependency RFC 8259 SIMD JSON parser and writer |
| `src/simd.rs` | cascading AVX-512BW / AVX2 / SSE4.2 / NEON / SWAR kernels (`find_byte`, `count_byte`, `match_len_simd`, `find_icase_simd`, `ByteSet`) |
| `src/fuzz.rs` | 8-bucket zero-dependency evolutionary, differential & metamorphic fuzz suite |
| `src/runner.rs` | native executor dispatch, `test` (`--affected`), `watch`, `ide` sync |
| `editors/zed-kaon/` | Zed v0.6.0 extension with Kaon LSP + `/kaon-*` Assistant slash commands |

`KAON_DEBUG=1 kaon setup build` shows where the time goes. Asking the system about files was most of it, so `is_file()` lists
each folder once.

`tests/meson` and `tests/meson-rust` have test projects of Meson, and the behaviour is modelled on Meson's source. Kaon has the same license,
Apache 2.0. Meson's guidelines don't allow contributions written with AI, which Kaon is: don't send code from here there.
