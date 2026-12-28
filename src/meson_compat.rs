//! Meson configuration compatibility & bridge:
//! - Reads existing Meson build directories (`meson-info/intro-*.json` + `build.ninja`) so
//!   `kaon compile`, `kaon test`, `kaon introspect`, `kaon graph`, `kaon analyze`, `kaon optimize`,
//!   `kaon doctor`, `kaon diff`, `kaon configure`, `kaon watch`, and `kaon ide` work seamlessly
//!   with Kaon's compatible optimizations (KGRF v3 `.kaon_graph`, parallel pre-stat, ShadowIndex,
//!   embedded Lithify compiler cache, KCAS, early cutoff, and CPM scheduling).
//! - Provides a content-hashed `meson setup` bridge fallback when a `meson.build` project uses
//!   Meson-only features outside Kaon's native zero-Python evaluator, forwarding all Meson-compatible
//!   optimizations while filtering out Kaon-exclusive options.

use crate::exec;
use crate::interp::Interp;
use crate::json::{self, Map, Value as Json};
use crate::util::*;
use crate::{State, is_agent_mode, paint};
use std::collections::BTreeMap;
use std::path::Path;

/// Returns true if `build` is a Meson-configured build directory (`meson-info/meson-info.json` + `build.ninja`).
pub fn is_meson_build_dir(build: &str) -> bool {
    is_file(&join(build, "meson-info/meson-info.json")) && is_file(&join(build, "build.ninja"))
}

/// Reads the source directory path from `meson-info/meson-info.json`.
pub fn load_meson_source_dir(build: &str) -> Option<String> {
    let text = read(&join(build, "meson-info/meson-info.json")).ok()?;
    let j: Json = json::from_str(&text).ok()?;
    let src = j["directories"]["source"].as_str()?;
    if src.is_empty() {
        None
    } else {
        Some(normalize(&slashes(src)))
    }
}

fn json_value_to_text(v: &Json) -> String {
    if let Some(s) = v.as_str() {
        s.to_string()
    } else if let Some(b) = v.as_bool() {
        b.to_string()
    } else if let Some(i) = v.as_i64() {
        i.to_string()
    } else if let Some(f) = v.as_f64() {
        f.to_string()
    } else if let Some(arr) = v.as_array() {
        arr.iter().map(json_value_to_text).collect::<Vec<_>>().join(",")
    } else {
        String::new()
    }
}

fn read_meson_info_json(build: &str, name: &str) -> Result<Json, String> {
    let p = join(build, &format!("meson-info/{name}"));
    let text = read(&p).map_err(|_| format!("{build} is missing {p}"))?;
    json::from_str(&text).map_err(|e| format!("{p}: {e}"))
}

/// Reads `meson-info/intro-buildoptions.json` and normalizes it to Kaon's `options.json` schema.
pub fn load_meson_options(build: &str) -> Result<Json, String> {
    let raw = read_meson_info_json(build, "intro-buildoptions.json")?;
    let mut out = Vec::new();
    for o in raw.as_array().into_iter().flatten() {
        let name = o["name"].as_str().unwrap_or_default();
        let value = json_value_to_text(&o["value"]);
        let description = o["description"].as_str().unwrap_or_default();
        let project = o["section"].as_str() == Some("user");
        out.push(json!({
            "name": name,
            "value": value,
            "description": description,
            "project": project,
        }));
    }
    Ok(Json::Array(out))
}

/// Reads `meson-info/intro-tests.json` and `intro-benchmarks.json` into Kaon's `tests.json` schema.
pub fn load_meson_tests(build: &str) -> Result<Json, String> {
    let project = read_meson_info_json(build, "intro-projectinfo.json")
        .ok()
        .and_then(|j| j["descriptive_name"].as_str().map(String::from))
        .unwrap_or_default();

    let mut tests = Vec::new();
    for (file, is_bench) in [("intro-tests.json", false), ("intro-benchmarks.json", true)] {
        let Ok(raw) = read_meson_info_json(build, file) else {
            if !is_bench {
                return Err(format!("{build} has no meson-info/{file}"));
            }
            continue;
        };
        for t in raw.as_array().into_iter().flatten() {
            let name = t["name"].as_str().unwrap_or_default().to_string();
            let suites: Vec<Json> = t["suite"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(|x| json!(x)))
                .collect();
            let cmd: Vec<Json> = t["cmd"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(|x| json!(x)))
                .collect();
            let mut env = Vec::new();
            if let Some(obj) = t["env"].as_object() {
                for (k, v) in obj {
                    env.push(json!([k, json_value_to_text(v)]));
                }
            } else if let Some(arr) = t["env"].as_array() {
                for pair in arr {
                    if let Some(p) = pair.as_array()
                        && p.len() == 2
                    {
                        env.push(json!([json_value_to_text(&p[0]), json_value_to_text(&p[1])]));
                    }
                }
            }
            let workdir = t["workdir"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| normalize(&slashes(s)))
                .unwrap_or_else(|| build.to_string());
            let timeout = t["timeout"].as_i64().unwrap_or(30);
            let should_fail = t["should_fail"] == true;
            let parallel = t["is_parallel"] != false;
            let priority = t["priority"].as_i64().unwrap_or(0);
            tests.push(json!({
                "name": name,
                "suites": suites,
                "cmd": cmd,
                "env": env,
                "workdir": workdir,
                "timeout": timeout,
                "should_fail": should_fail,
                "parallel": parallel,
                "priority": priority,
                "is_benchmark": is_bench,
            }));
        }
    }

    Ok(json!({
        "project": project,
        "env": [],
        "setups": [],
        "tests": tests,
    }))
}

/// Reads `meson-info/intro-*.json` and normalizes them into Kaon's `introspect.json` schema.
pub fn load_meson_introspect(build: &str) -> Result<Json, String> {
    let src_dir = load_meson_source_dir(build).unwrap_or_default();
    let proj_raw = read_meson_info_json(build, "intro-projectinfo.json")?;
    let subprojects: Vec<Json> = proj_raw["subprojects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            s.as_str()
                .or_else(|| s["name"].as_str())
                .map(|n| json!(n))
        })
        .collect();
    let projectinfo = json!({
        "descriptive_name": proj_raw["descriptive_name"].as_str().unwrap_or_default(),
        "version": proj_raw["version"].as_str().unwrap_or("undefined"),
        "subproject_dir": proj_raw["subproject_dir"].as_str().unwrap_or("subprojects"),
        "subprojects": subprojects,
    });

    let mut targets = Vec::new();
    let mut custom_targets = Vec::new();
    if let Ok(raw_targets) = read_meson_info_json(build, "intro-targets.json") {
        for t in raw_targets.as_array().into_iter().flatten() {
            let name = t["name"].as_str().unwrap_or_default().to_string();
            let ty = t["type"].as_str().unwrap_or_default().to_string();
            let build_by_default = t["build_by_default"] != false;
            let filenames: Vec<String> = t["filename"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().map(|s| normalize(&slashes(s))))
                .collect();
            let rel_outputs: Vec<String> = filenames
                .iter()
                .map(|f| relative(f, build).unwrap_or_else(|| f.clone()))
                .collect();
            let id = rel_outputs
                .first()
                .cloned()
                .unwrap_or_else(|| t["id"].as_str().unwrap_or(&name).to_string());

            if ty == "custom" || ty == "run" {
                custom_targets.push(json!({
                    "name": name,
                    "id": id,
                    "type": ty,
                    "outputs": rel_outputs,
                    "depends_on": [],
                    "build_by_default": build_by_default,
                    "run_only": ty == "run",
                }));
                continue;
            }

            let mut sources: Vec<String> = Vec::new();
            let mut is_rust = false;
            let mut unity_eligible = 0usize;
            let mut inc_count = 0usize;
            for ts in t["target_sources"].as_array().into_iter().flatten() {
                let lang = ts["language"].as_str().unwrap_or_default();
                if lang == "rust" {
                    is_rust = true;
                }
                for p in ts["parameters"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                    if p.starts_with("-I") || p == "-isystem" {
                        inc_count += 1;
                    }
                }
                for s in ts["sources"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                    let norm = normalize(&slashes(s));
                    if matches!(lang, "c" | "cpp" | "objc" | "objcpp") {
                        unity_eligible += 1;
                    }
                    sources.push(norm);
                }
            }

            let subdir = t["defined_in"]
                .as_str()
                .map(|d| {
                    let norm = normalize(&slashes(d));
                    let parent = dirname(&norm);
                    if !src_dir.is_empty() {
                        match relative(parent, &src_dir) {
                            Some(r) if r == "." => String::new(),
                            Some(r) => r,
                            None => String::new(),
                        }
                    } else {
                        String::new()
                    }
                })
                .unwrap_or_default();
            let subproject = t["subproject"].as_str().unwrap_or_default().to_string();

            targets.push(json!({
                "name": name,
                "id": id,
                "type": ty,
                "filename": filenames,
                "sources": sources,
                "subdir": subdir,
                "subproject": subproject,
                "build_by_default": build_by_default,
                "is_rust": is_rust,
                "source_count": sources.len() as i64,
                "unity_eligible": if is_rust { 0 } else { unity_eligible as i64 },
                "object_count": sources.len() as i64,
                "header_dep_count": 0,
                "include_dir_count": inc_count as i64,
                "link_with": [],
                "link_whole": [],
                "extracted_from": [],
                "generated_from": [],
            }));
        }
    }

    let compilers = read_meson_info_json(build, "intro-compilers.json").unwrap_or_else(|_| {
        json!({
            "host": Json::Object(Map::new()),
            "build": Json::Object(Map::new()),
        })
    });
    let dependencies = read_meson_info_json(build, "intro-dependencies.json").unwrap_or_else(|_| Json::Array(vec![]));
    let buildsystem_files: Vec<Json> = read_meson_info_json(build, "intro-buildsystem_files.json")
        .ok()
        .and_then(|j| j.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(|s| json!(normalize(&slashes(s)))))
        .collect();

    Ok(json!({
        "projectinfo": projectinfo,
        "targets": targets,
        "custom_targets": custom_targets,
        "dependencies": dependencies,
        "compilers": compilers,
        "buildsystem_files": buildsystem_files,
    }))
}

/// Returns true when a native `meson.build` evaluation error indicates an unsupported Meson feature
/// rather than a user syntax, assertion, or explicit `error()` failure.
pub fn should_try_bridge(err: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "Kaon doesn't",
        "doesn't download subprojects",
        "doesn't support",
        "isn't supported",
        "unknown module",
        "unknown method",
        "unknown function",
        "unknown argument",
        "unknown keyword",
        "CMake",
    ];
    PATTERNS.iter().any(|p| err.contains(p))
}

/// Options exclusive to Kaon that upstream Meson does not recognize.
fn is_kaon_only_option(name: &str) -> bool {
    matches!(
        name,
        "b_target"
            | "b_stdlib"
            | "b_symbols"
            | "b_runtimes"
            | "b_libcxx_hardening"
            | "b_libcxx_abi"
            | "b_pgo_dir"
    )
}

/// Translates Kaon options and active profile settings into Meson-compatible `-D` arguments.
/// Returns `(meson_args, skipped_kaon_only_options)`.
pub fn forward_compatible_options(state: &State, i: &Interp) -> (Vec<String>, Vec<String>) {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    // Include profile-applied compatible built-ins first so explicit CLI `-D` overrides them.
    for key in [
        "buildtype",
        "optimization",
        "debug",
        "b_ndebug",
        "b_lto",
        "b_lto_mode",
        "b_sanitize",
        "b_lundef",
        "b_pgo",
        "unity",
        "unity_size",
        "warning_level",
        "werror",
        "default_library",
        "backend_max_links",
    ] {
        if let Some(v) = i.opts.given.get(key) {
            merged.insert(key.to_string(), v.clone());
        }
    }
    for (k, v) in &state.options {
        merged.insert(k.clone(), v.clone());
    }

    let mut args = Vec::new();
    let mut skipped = Vec::new();
    for (k, v) in merged {
        if is_kaon_only_option(&k) {
            skipped.push(k);
            continue;
        }
        match (k.as_str(), v.as_str()) {
            // Kaon's `unity=smart` has no Meson equivalent; keep Meson's `unity=off` so
            // Kaon's executor-level optimizations (KGRF v3, Lithify, KCAS) remain active.
            ("unity", "smart") => args.push("-Dunity=off".into()),
            // Meson supports `b_pgo=off|generate|use`, not Kaon's `auto`.
            ("b_pgo", "auto") => skipped.push(k),
            // Meson accepts `default` or `thin` for `b_lto_mode`, not `full`.
            ("b_lto_mode", "full") => args.push("-Db_lto_mode=default".into()),
            _ => args.push(format!("-D{k}={v}")),
        }
    }
    (args, skipped)
}

/// Content-hashed `meson setup` bridge with compatible optimization forwarding and KGRF v3 pre-warm.
pub fn run_bridge(state: &State, build: &str, i: &Interp, reason: &str) -> Result<(), String> {
    let start = std::time::Instant::now();
    let private = format!("{build}/kaon-private");
    mkdir(&private)?;
    let hash_path = format!("{private}/meson_bridge.hash");
    let sig = compute_meson_tree_hash(state);

    let ninja_exists = is_file(&join(build, "build.ninja"));
    let hash_matches = read(&hash_path).is_ok_and(|old| old.trim() == sig);
    let (compat_args, skipped) = forward_compatible_options(state, i);

    if ninja_exists && hash_matches {
        if !is_agent_mode() {
            println!("Meson bridge: {} ({reason})", paint("up-to-date (content-hash skip)", 2));
        }
    } else {
        let meson = which("meson").ok_or_else(|| {
            format!("meson.build needs the Meson bridge ({reason}), but `meson` was not found in PATH")
        })?;
        if !is_agent_mode() {
            println!("Meson bridge: invoking `meson setup` ({reason})");
            if !skipped.is_empty() {
                println!("  Skipped Kaon-only options for Meson compatibility: {}", skipped.join(", "));
            }
        }

        let mut cmd = vec![meson, "setup".into(), build.to_string(), state.src.clone()];
        if is_file(&join(build, "meson-private/coredata.dat")) {
            cmd.push("--reconfigure".into());
        }
        for nf in &state.native {
            cmd.push("--native-file".into());
            cmd.push(nf.clone());
        }
        for cf in &state.cross {
            cmd.push("--cross-file".into());
            cmd.push(cf.clone());
        }
        cmd.extend(compat_args);

        let out = run(&cmd, &state.src, &[], None)?;
        if !is_agent_mode() {
            if !out.out.is_empty() {
                print!("{}", out.out);
            }
            if !out.err.is_empty() {
                eprint!("{}", out.err);
            }
        }
        if out.code != 0 {
            return Err(format!("meson setup failed with exit code {}", out.code));
        }
        write_if_changed(&hash_path, &format!("{sig}\n"))?;
    }

    write_if_changed(&format!("{build}/.gitignore"), "# Written by Kaon.\n*\n")?;
    state.save(build)?;

    // Pre-warm `.kaon_graph` (KGRF v3 binary graph snapshot) directly over `build.ninja`.
    let _ = std::fs::remove_file(format!("{build}/.kaon_graph"));
    let _ = exec::load_graph(build);

    if is_agent_mode() {
        println!(
            "{}",
            json!({
                "kaon": "configure",
                "mode": "meson-bridge",
                "reason": reason,
                "build": build,
                "skipped_kaon_only_options": skipped,
                "elapsed_s": (start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            })
        );
    } else {
        println!(
            "Meson bridge ready in {:.2}s — run `kaon compile -C {build}` to build with internal Shuriken + Lithify + KCAS.",
            start.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

/// Applies `-D` option updates to an existing Meson build directory via `meson configure`,
/// then refreshes Kaon's `.kaon_graph` snapshot.
pub fn reconfigure_meson_build(build: &str, changes: &BTreeMap<String, String>) -> Result<(), String> {
    let meson = which("meson")
        .ok_or_else(|| "modifying options in a Meson build directory requires `meson` in PATH".to_string())?;
    let mut cmd = vec![meson, "configure".into(), build.to_string()];
    for (k, v) in changes {
        if is_kaon_only_option(k) {
            continue;
        }
        match (k.as_str(), v.as_str()) {
            ("unity", "smart") => cmd.push("-Dunity=off".into()),
            ("b_pgo", "auto") => {}
            ("b_lto_mode", "full") => cmd.push("-Db_lto_mode=default".into()),
            _ => cmd.push(format!("-D{k}={v}")),
        }
    }
    let out = run(&cmd, build, &[], None)?;
    if !is_agent_mode() {
        if !out.out.is_empty() {
            print!("{}", out.out);
        }
        if !out.err.is_empty() {
            eprint!("{}", out.err);
        }
    }
    if out.code != 0 {
        return Err(format!("meson configure failed with exit code {}", out.code));
    }
    let _ = std::fs::remove_file(format!("{build}/.kaon_graph"));
    let _ = exec::load_graph(build);
    Ok(())
}

fn compute_meson_tree_hash(state: &State) -> String {
    let mut acc = String::new();
    for (k, v) in &state.options {
        acc.push_str(&format!("opt:{k}={v}\n"));
    }
    if let Some(p) = &state.profile {
        acc.push_str(&format!("profile:{p}\n"));
    }
    for f in &state.native {
        acc.push_str(&format!("native:{f}\n"));
        if let Ok(t) = read(f) {
            acc.push_str(&sha1(&t));
            acc.push('\n');
        }
    }
    for f in &state.cross {
        acc.push_str(&format!("cross:{f}\n"));
        if let Ok(t) = read(f) {
            acc.push_str(&sha1(&t));
            acc.push('\n');
        }
    }
    fn walk(dir: &Path, acc: &mut String, depth: usize) {
        if depth > 8 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "build" || name == "target" || name == "builddir" {
                continue;
            }
            let p = e.path();
            if p.is_dir() {
                walk(&p, acc, depth + 1);
            } else if matches!(name.as_str(), "meson.build" | "meson.options" | "meson_options.txt") {
                if let Ok(meta) = e.metadata() {
                    let len = meta.len();
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    acc.push_str(&format!("{}:{len}:{mtime}\n", slashes(&p.to_string_lossy())));
                }
            }
        }
    }
    walk(Path::new(&state.src), &mut acc, 0);
    sha1(&acc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_dir(tag: &str) -> String {
        static N: AtomicUsize = AtomicUsize::new(0);
        let id = N.fetch_add(1, Ordering::Relaxed);
        let d = slashes(&std::env::temp_dir().join(format!("kaon_meson_compat_{tag}_{}_{id}", std::process::id())).to_string_lossy());
        let _ = std::fs::remove_dir_all(&d);
        mkdir(&d).unwrap();
        d
    }

    #[test]
    fn meson_build_dir_introspection_options_and_tests() {
        let root = tmp_dir("intro");
        let src = join(&root, "src");
        let build = join(&root, "build");
        let info = join(&build, "meson-info");
        mkdir(&src).unwrap();
        mkdir(&info).unwrap();

        std::fs::write(join(&build, "build.ninja"), "build all: phony\ndefault all\n").unwrap();
        std::fs::write(
            join(&info, "meson-info.json"),
            format!(r#"{{"directories": {{"source": "{src}", "build": "{build}"}}}}"#),
        )
        .unwrap();
        std::fs::write(
            join(&info, "intro-projectinfo.json"),
            r#"{"descriptive_name": "demo", "version": "1.2.3", "subproject_dir": "subprojects", "subprojects": [{"name": "sub1"}]}"#,
        )
        .unwrap();
        std::fs::write(
            join(&info, "intro-buildoptions.json"),
            r#"[{"name": "buildtype", "value": "release", "description": "Build type", "section": "core"},
                {"name": "enable_simd", "value": true, "description": "Enable SIMD", "section": "user"}]"#,
        )
        .unwrap();
        std::fs::write(
            join(&info, "intro-targets.json"),
            format!(
                r#"[{{"name": "app", "id": "app@exe", "type": "executable", "defined_in": "{src}/meson.build",
                     "filename": ["{build}/app"], "build_by_default": true,
                     "target_sources": [{{"language": "cpp", "parameters": ["-I{src}/include"], "sources": ["{src}/main.cpp"]}}]}}]"#
            ),
        )
        .unwrap();
        std::fs::write(
            join(&info, "intro-tests.json"),
            format!(
                r#"[{{"name": "smoke", "suite": ["unit"], "cmd": ["{build}/app"], "env": {{"FOO": "bar"}}, "workdir": null, "timeout": 15, "should_fail": false, "is_parallel": true, "priority": 0}}]"#
            ),
        )
        .unwrap();
        std::fs::write(join(&info, "intro-benchmarks.json"), "[]").unwrap();
        std::fs::write(join(&info, "intro-compilers.json"), r#"{"host": {}, "build": {}}"#).unwrap();
        std::fs::write(join(&info, "intro-dependencies.json"), "[]").unwrap();
        std::fs::write(
            join(&info, "intro-buildsystem_files.json"),
            format!(r#"["{src}/meson.build"]"#),
        )
        .unwrap();

        assert!(is_meson_build_dir(&build));
        assert_eq!(load_meson_source_dir(&build).as_deref(), Some(normalize(&src).as_str()));

        let opts = load_meson_options(&build).unwrap();
        let arr = opts.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"].as_str(), Some("buildtype"));
        assert_eq!(arr[0]["project"].as_bool(), Some(false));
        assert_eq!(arr[1]["name"].as_str(), Some("enable_simd"));
        assert_eq!(arr[1]["value"].as_str(), Some("true"));
        assert_eq!(arr[1]["project"].as_bool(), Some(true));

        let meta = load_meson_introspect(&build).unwrap();
        assert_eq!(meta["projectinfo"]["descriptive_name"].as_str(), Some("demo"));
        assert_eq!(meta["targets"].as_array().unwrap().len(), 1);
        assert_eq!(meta["targets"][0]["id"].as_str(), Some("app"));
        assert_eq!(meta["targets"][0]["unity_eligible"].as_i64(), Some(1));

        let tests = load_meson_tests(&build).unwrap();
        assert_eq!(tests["project"].as_str(), Some("demo"));
        let t_arr = tests["tests"].as_array().unwrap();
        assert_eq!(t_arr.len(), 1);
        assert_eq!(t_arr[0]["name"].as_str(), Some("smoke"));
        assert_eq!(t_arr[0]["workdir"].as_str(), Some(build.as_str()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compatible_option_forwarding_and_bridge_detection() {
        assert!(should_try_bridge("Kaon doesn't know the module `gnome`"));
        assert!(should_try_bridge("unknown method `foo`"));
        assert!(!should_try_bridge("meson.build:2: error: deliberate failure"));
        assert!(!should_try_bridge("meson.build:3: assertion failed"));
    }
}
