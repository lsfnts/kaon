# Kaon

Kaon configures C, C++ and Rust projects that have `meson.build` files, and builds them with
[Shuriken](https://github.com/lsfnts/shuriken). It's a rewrite in Rust of the part of
[Meson](https://github.com/mesonbuild/meson) that such projects use, with the language of Meson 1.13.1. It needs no
Python.

```
kaon setup build            # reads meson.build, writes build/build.shuriken
kaon compile -C build       # or: shuriken -C build
kaon test -C build
kaon configure build -Doption=value
```

`kaon --help` lists the options. `shuriken` has to be in `PATH`, or its path in the variable `SHURIKEN`.

## Differences from Meson

- **Faster.** Checks run in parallel, and their results are shared by all build folders. Godot Substrate, with 2,400
  steps, takes 1.4 s to configure the first time and 0.5 s after that, instead of 16 s.
- **`depend_env`** in `custom_target()`: names of environment variables that the command uses. It runs again when one of
  them changes. Meson doesn't know this argument.
- **Stale libraries:** on Windows, a library loses the objects of sources that were removed from it.
- **An argument that Kaon doesn't know is an error,** not a warning, as ignoring it would build something else. Only
  installing is skipped with a warning, as the build is the same without it.
- **A smaller build file.** What all sources of a target have in common is written once: 1.9 MB instead of 19 MB for
  Godot Substrate, which Shuriken reads on every build.

## What it has

- Languages: C, C++, Objective-C and Objective-C++, assembly in these, and Rust.
- Compilers: Clang and GCC, natively and with cross files, and through ccache, sccache, kache and lithify. For Rust, rustc
  with the target that fits the C compiler: with MinGW, that is `*-pc-windows-gnullvm` or `-gnu`, which has to be installed.
- Rust: programs, all kinds of libraries, procedural macros, unit tests, linking with C and C++ in both directions, and
  `rust-project.json` for rust-analyzer. Crates from Cargo and `bindgen` aren't supported.
- Programs, static and shared libraries, precompiled headers, custom targets, tests, subprojects that are already there,
  and dependencies from pkg-config, `find_library()`, `threads` and the Vulkan SDK.
- Modules: `fs`, `python` (only to find Python), `rust` (only `test()` and `proc_macro()`) and `windows` (only
  `compile_resources()`).

What it doesn't have: installing, MSVC, Fortran, D, Java, C#, Vala, Swift and Cython, downloading subprojects, CMake
dependencies and subprojects, `generator()`, unity builds, coverage, and the other modules and backends. Apart from
installing, these stop with an error that says so.

## Working on it

```
cargo build --release
cargo test --release                  # needs clang and shuriken in PATH for some tests
cargo test --release -- --ignored     # also Meson's own test projects, as far as Kaon supports them
```

`tools/compare.py` compares what Meson and Kaon write for the same project, step by step. That is how to check a change:
set the project up with both, with the same options, and run `tools/compare.py MESON_FOLDER KAON_FOLDER`.

| File | |
|---|---|
| `src/parse.rs` | the language: words, expressions, statements |
| `src/interp.rs` | runs it: variables, operators, methods of values |
| `src/funcs.rs` | functions such as `executable()`, methods of compilers, modules |
| `src/toolchain.rs` | finds compilers, runs checks and keeps their results |
| `src/rustc.rs` | the same for Rust |
| `src/backend.rs` | writes `build.shuriken` and `compile_commands.json` |
| `src/backend/rust.rs` | the Rust part of that |
| `src/simd.rs` | searches text with AVX-512, AVX2, SSE4.2 or NEON |
| `src/runner.rs` | runs Shuriken and tests |

`KAON_DEBUG=1 kaon setup build` shows where the time goes. Asking the system about files was most of it, so `is_file()` lists
each folder once.

`tests/meson` and `tests/meson-rust` have test projects of Meson, and the behaviour is modelled on Meson's source. Kaon has the same license,
Apache 2.0. Meson's guidelines don't allow contributions written with AI, which Kaon is: don't send code from here there.
