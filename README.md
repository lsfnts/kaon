# Kaon

Kaon configures C and C++ projects that have `meson.build` files, and builds them with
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
  steps, takes 2 s to configure the first time and 1.2 s after that, instead of 16 s.
- **`depend_env`** in `custom_target()`: names of environment variables that the command uses. It runs again when one of
  them changes. Meson doesn't know this argument.
- **Stale libraries:** on Windows, a library loses the objects of sources that were removed from it.
- **An argument that Kaon doesn't know is an error,** not a warning, as ignoring it would build something else.

## What it has

- Languages: C, C++, Objective-C and Objective-C++, and assembly in these.
- Compilers: Clang and GCC, natively and with cross files, and through ccache, sccache, kache and lithify.
- Programs, static and shared libraries, precompiled headers, custom targets, tests, subprojects that are already there,
  and dependencies from pkg-config, `find_library()`, `threads` and the Vulkan SDK.
- Modules: `fs`, `python` (only to find Python) and `windows` (only `compile_resources()`).

What it doesn't have: installing, MSVC, Fortran, Rust, D, Java, C#, Vala, Swift and Cython, downloading subprojects, CMake
dependencies and subprojects, `generator()`, unity builds, coverage, and the other modules and backends. These stop with an
error that says so.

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
| `src/backend.rs` | writes `build.shuriken` and `compile_commands.json` |
| `src/runner.rs` | runs Shuriken and tests |

`tests/meson` has test projects of Meson, and the behaviour is modelled on Meson's source. Kaon has the same license,
Apache 2.0. Meson's guidelines don't allow contributions written with AI, which Kaon is: don't send code from here there.
