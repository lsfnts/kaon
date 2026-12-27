# Fixes from the review of `56186c271..252401e46`

`[x]` fixed, and confirmed by a test. `[ ]` open. "(unconfirmed)" was found by reading, and needs reproducing first.

## 1. Executor (`src/exec.rs`)

- [x] E1 A failed step that left an output counts as up to date in the next build — test `unfinished_steps`
- [x] E2 Sources that include a regenerated header are only recompiled by the second build — tests `builds_again_what_changed`, `build_and_test`
- [x] E3 Two outputs of one step as inputs: panic in debug builds, steps may start too early in release builds — `builds_again_what_changed`, `meson_projects`
- [x] E4 `depend_env` is ignored (`env_deps` is never read) — `build_and_test`; the same for `option_env!()` — `rust`
- [x] E5 `--cas` restores old objects after a header was edited — `cas_knows_headers`
- [x] E6 Custom commands break if the path has a space — `meson_projects`
- [x] E7 A step that leaves its output unchanged runs in every build — `builds_again_what_changed`
- [x] E8 Non-ASCII paths and arguments are garbled — `builds_again_what_changed`
- [x] E9 Interrupting a build loses the header dependencies of what was compiled — `unfinished_steps`
- [x] E10 Arguments with `&`, `|`, `<`, `>`, `;`, `%` go through `cmd.exe` — `builds_again_what_changed`

## 2. Compiler cache (`src/lithify.rs`)

- [x] C1 A project can get the object of another one, built with other headers — test `built_in_cache`
- [x] C2 Edits after `//` in strings are ignored — files are hashed as they are; unit tests in `lithify.rs`
- [x] C3 Compiles without a depfile are stored as if they had no headers (also clang-cl) — not cached any more; unit tests
- [x] C4 rustc: changed `--extern` libraries and `option_env!` are missed — both count now, see section 7
- [x] C5 The same source with another `-o` restores to the first output's path — unit tests
- [x] C6 Changed C++ modules are missed — their files count now, see section 7; the old result was never reproduced
- [x] C7 Test `lithify` expects objects in the store of the external lithify — replaced by `only_internal_tools`, see section 9

- [x] C8 A new header that hides one that was used, earlier in the include path, isn't noticed, also by the build itself —
  test `new_header_in_front`

Known limits of C8: headers added to the compiler's own folders, files that `__has_include` asked for in vain, and names
that start with `../`.

## 3. Formatter (`src/fmt.rs`)

Unit tests in `fmt.rs`. Both formatters also return the original text if any token would change.

- [x] F1 Non-ASCII text is corrupted, in C++ and in build files — `keeps_text_that_is_not_ascii`
- [x] F2 Wrapping splits numbers such as `0.75`, and `...` — `wrapping_keeps_numbers_and_ellipses_whole`
- [x] F3 Contents of strings continued with `\` are changed — `lines_with_a_backslash_stay_as_they_are`
- [x] F4 `#include` lines in raw strings and comments are sorted — `only_sorts_real_includes`
- [x] F5 Sorting includes breaks headers that depend on order — `keeps_the_order_that_headers_need`
- [x] F6 Digit separators (`1'000`) and raw strings confuse the indentation — `literals_dont_confuse_the_indentation`
- [x] F7 `auto_include_for_diagnostics` in `refactor.rs` still sorts blocks with `windows.h` and the like — `beyond_sota_cpp23_refactorings_and_speculative_clang_verify`
- [x] F8 `kaon fmt` stops at the first file that isn't UTF-8 — `formats_the_rest`
- [x] F9 Sorting includes can be turned off: `--no-sort-includes`, or `SortIncludes: Never` in `.clang-format` — `sorting_can_be_turned_off`.
  It is on by default, and can still move a header that depends on its place and isn't on the list

## 4. Commands

- [x] K1 `kaon refactor rename` writes without `--apply`, and rejects `--apply` — test `rename_needs_apply`
- [x] K2 `kaon ide` fails without `-C` — `ide_finds_the_build_folder`
- [x] K3 `kaon test --affected` skips all tests if the project is in a subfolder of the repository, or git fails — `affected_tests`

## 5. Editor and refactoring

- [x] L1 Security: any local user can make the LSP daemon run a program — `only_clients_with_the_token_get_in`
- [x] L2 Wrong columns and crashes on lines with non-ASCII text — `columns_are_those_of_the_client`; the LSIF output has no test
- [x] L3 Errors stay after the header that caused them was fixed — `errors_go_away_with_their_cause_in_a_header`
- [x] L4 No errors are shown with GCC, because of flags only Clang has — `a_compiler_that_fails_is_an_error`
- [x] L5 String macros in `compile_commands.json` are split wrongly — `splits_commands_as_the_system_does`
- [x] L6 "Inline variable" duplicates calls, and ignores changes to what the initializer reads — `inline_variable_only_where_the_value_stays_the_same`

## 6. Configuring

- [x] M1 Adding an `import` to a C++ source doesn't configure again — `new_module_import`
- [x] M2 A module that imports another one couldn't be used: Clang wasn't told about the second — `cached_modules_and_crates`

## 7. Ideas

- [x] Edits in comments don't compile again, without hiding real edits — `comment_edits`, and unit tests in `lithify.rs`;
  `finds_the_comments_that_clang_finds` compares with Clang on real code
- [x] Cache C++ modules with Clang — `cached_modules_and_crates`, `modules_with_all_that_they_import`
- [x] Cache Rust libraries (`rlib`) — `cached_modules_and_crates`, `crates_with_all_that_they_use`. Not those that use
  procedural macros or have C libraries linked into them, and not programs

## 8. Linux

- [x] U1 With `--cas`, programs come back from the store without permission to run — `new_header_in_front`,
  `cas_store_put_and_restore`
- [x] U2 After Rust moves to another folder, programs with a shared standard library look for it in the old one, because
  Kaon remembered the folder by the version — `rust`, if an earlier run used the same version elsewhere
- [x] U3 Login of `kaon lsp`: a client that sends its login slowly keeps a thread for up to 21 minutes, now 10 seconds —
  read only, no test
- [x] U4 `kaon lsp --daemon` if another user of the machine takes its port, 47391, while the real server listens elsewhere:
  they could pass the login on to the real one, and then read and change what is sent. The proofs are only good for one
  address now — `only_clients_with_the_token_get_in`

## 10. The language server in big projects

Measured with `scene/main/node.cpp` of Godot, 4340 lines, in a project with 11500 files.

- [x] S1 An edit takes 38 s and up to 6.5 GB, now 2 s and 0.5 GB: headers are compiled once and kept, and Clang's syntax
  tree is read while it's written — `the_same_with_compiled_headers`, `splits_after_the_headers`
- [x] S2 Everybody waits while a file is checked or a project is read — `checks_in_the_background`,
  `answers_requests_for_diagnostics_when_they_are_known`
- [x] S3 Each edit makes the maps of all symbols again — `an_edit_changes_the_maps_as_a_rebuild`
- [x] S4 The index is JSON, and is compressed and saved each time that a project is opened — `a_saved_index_is_the_same`

- [x] S5 Files with C++ modules are checked with all their headers each time, and everybody waits while modules are compiled
  — `modules_with_compiled_headers`
- [x] S6 The same in projects that are built with GCC. GCC also refused every header, so that each showed an error —
  `gcc_with_compiled_headers`, `checks_with_gcc`
- [x] S7 An edit of a header or a module that isn't saved doesn't count for the files that use it —
  `edits_that_are_not_saved_count_for_others`, `headers_that_are_not_saved`; tried in Gram 3.7.0
- [x] S8 A file with `module m;` is taken for the module, instead of the one with `export module m;` —
  `dependency_stamp_follows_headers`

Known limits: GCC doesn't use compiled headers in files with modules, so that it reads all of them each time. It only reads
what is saved: until then, Clang says what is wrong in files that use the header, or nobody does without Clang.

## 9. Internal tools and profiles

- [x] I1 Lithify and Shuriken are always those in Kaon. `LITHIFY_EXTERNAL`, `KAON_EXTERNAL_SHURIKEN` and `SHURIKEN` do
  nothing — `only_internal_tools`
- [x] P1 `profile=release` is in the help, but only works if the project has a file for it — `profiles`
- [x] P2 `optimization` or `debug` in `custom.ini` or a profile count over a `buildtype` that is given later — `profiles`,
  `a_later_build_type_counts`
- [x] X1 The editor extension names a grammar for build files that it doesn't have, highlights nodes that don't exist, and
  has a slash command without a working program behind it — the queries were run on a sample with tree-sitter
- [x] P3 Profiles can start from others, work with `kaon setup --profile`, and are listed by `kaon profiles` — `profiles`

## 11. xclang

All changes are in Kaon: nothing here needs another xclang. Each step gets its own tests and commit. Only X9 depends on
another step, X8.

- [x] X2 Default compiler, `import std`, `b_target`, AddressSanitizer with its own libc++, ThinLTO with a cache, `b_symbols` —
  `xclang_by_default`, `import_std`, `xclang_target`

### Step 1: small gaps

- [x] X3 `b_stdlib=default|platform`: `-stdlib=platform` for each compile, link, check and link of Rust, C too, as it selects
  other settings of the target. Refuse it with `b_runtimes=source`, and leave out xclang's libc++ for AddressSanitizer.
  Done when a program uses the system's C++ library, and its `import std` that of the same library or a clear error —
  `stdlib_platform`
- [x] X4 `import std` with Microsoft's STL. `module_manifest` looks for `modules/modules.json` of the toolset whose headers
  Clang reads: `"library": "microsoft/STL"` with a list `module-sources`, unlike libc++'s. `std_module` copies `std.ixx` as
  `.cppm` with `<malloc.h>` after `<intrin.h>`, which Clang 23 needs for ARM64. Done when `import_std` also passes there —
  verified with Visual Studio 18 (`x86_64-pc-windows-msvc -Db_stdlib=platform`)
- [x] X5 Sanitizers that a target doesn't have fail when linking. Refuse them when configuring, and name those it has:
  look for their libraries in `lib/clang/*/lib/<target>`. Done when `b_sanitize=thread` for MinGW gives that error —
  `unavailable_sanitizers`
- [x] X13 Test the other sanitizers. `b_sanitize` passes them on to Clang, but only `address` for MinGW was tried. What xclang
  has:

  | Target | `address` | `undefined` | `thread` | `leak` | `memory` | libFuzzer |
  |---|---|---|---|---|---|---|
  | Linux, glibc | yes | yes | yes | yes | X9 | yes |
  | Linux, musl | | yes | | | | |
  | Windows, MinGW x64 | yes | yes | | | | |
  | Windows, MinGW ARM64 | | yes | | | | |
  | Windows, MSVC x64 | yes | yes | | | | yes |
  | Windows, MSVC ARM64 | | yes | | | | |
  | macOS | yes | yes | yes | yes | | yes |

  Done when `undefined` reports an error on Windows, and `thread` and `leak` in WSL — `sanitizers_ubsan_tsan_lsan`
- [x] X14 Programs for libFuzzer: `-fsanitize=fuzzer` brings its own `main()`, so it only fits some programs, and the rest
  needs `fuzzer-no-link`. Today, `cpp_args` and `link_args` of a target do that. Decide whether `executable()` gets an
  argument for it. Done when a fuzzer finds a planted error — `cpp_args`/`link_args` kept (no new argument);
  `libfuzzer_finds_bug`
- [x] X6 The first `import std` in a target without modules doesn't configure again, as M1 did for others. Done when the build
  after such an edit works, without configuring for each edit of any C++20 source — `first_import_std_reconfigures`

### Step 2: profiles of what programs do

- [x] X7 `b_pgo=off|generate|use|auto`, for C, C++, Objective-C and Rust, with Clang only. Not for programs that run while
  building. Tried by hand: xclang and Rust 1.101 both have LLVM 23.1.8, and their profiles can be merged into one —
  `pgo_generate_use_and_auto`
  - `generate`: programs write their profiles to a folder that `use` knows too, with the target in its name, as options name
    the build folder and the two have different ones. `b_pgo_dir` chooses another
  - `use`: merges them with `llvm-profdata` before the build if there are new ones, which compiles again. Stops with an
    error if there are none
  - `auto`: does all of it with one command. If there are no profiles yet, builds with `generate`, runs the benchmarks of the
    project, or its tests if it has none, merges the profiles, and builds with `use`. Later builds keep the profiles, as
    Clang ignores those of functions that changed. `--retrain` makes new ones. Stops with an error if the project has
    neither benchmarks nor tests, or if its programs can't run here
  - The folder for `generate` has to be next to the one for `use`: Clang names `static` functions with the path that a source
    has from the build folder, and would not find them otherwise
  - Compiles with `-fprofile-use` aren't cached now. That is safe, but slow: the merged file could count in the key
  - Done when tests go through generate, run and use, and through `auto` in one command, a `static` function gets its
    profile, and new profiles compile again

### Step 3: the C++ library from source

- [x] X8 `b_runtimes=prebuilt|source`, with `b_libcxx_hardening`, `b_libcxx_abi`, and no exceptions or RTTI if `cpp_eh` and
  `cpp_rtti` say so. Run CMake on `libc++/src/runtimes` with xclang's `runtimes-cxx.cmake`, instead of a copy of that in
  Kaon, which would get old. CMake and Python are only needed for this option. — `runtimes_from_source_hardening_and_cache`
  - Each variant is built once, in a folder of the user's cache that is named after the options, the target and the
    stamp of the compiler. Two builds at the same time must not break it: build elsewhere, then rename
  - Its headers go before the others, links get `-nostdlib++` and its libraries, and `import std` uses its modules
  - libunwind stays without sanitizers, and programs that run while building keep the prebuilt libraries
  - Not for Microsoft's ABI, where xclang doesn't support it either
  - Done when a hardened library stops at an error that the prebuilt one doesn't see, and a second project builds nothing

### Step 4: MemorySanitizer

- [x] X9 `b_sanitize=memory` selects X8 by itself, for the Linux targets with glibc only. Also builds its runtime
  (`runtimes-compiler-rt.cmake`), which goes into programs with `--whole-archive` and `--export-dynamic`. Done when a
  program that is built on Windows reports a read of uninitialized memory in WSL — `msan_in_wsl`

### Not tested yet

- [ ] X10 Rust with `b_target` for Linux, with glibc and musl. Needs `rustup target add`, and WSL to run the programs
- [ ] X11 macOS: linking, `b_symbols` with a `.dSYM`, and the cache of ThinLTO. Needs Apple's SDK, whose license only the user
  can accept, and a Mac to run the programs
- [ ] X12 Microsoft's ABI with an SDK from `xclang sdk fetch windows`: only tried with the variables of Visual Studio
