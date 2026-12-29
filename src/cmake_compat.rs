//! CMake configuration compatibility & optimization forwarding:
//! - Reads existing CMake-configured Ninja build directories (`CMakeCache.txt` + `build.ninja`,
//!   optional CMake File API `.cmake/api/v1/reply/`, `CTestTestfile.cmake`, and `compile_commands.json`)
//!   so `kaon compile`, `kaon test`, `kaon introspect`, `kaon graph`, `kaon analyze`, `kaon optimize`,
//!   `kaon doctor`, `kaon diff`, `kaon configure`, `kaon watch`, and `kaon ide` work seamlessly
//!   with Kaon's compatible optimizations (KGRF v3 `.kaon_graph`, parallel pre-stat, ShadowIndex,
//!   embedded Lithify compiler cache, KCAS, early cutoff, and CPM scheduling).
//! - Forwards Kaon profile/build options as CMake-compatible optimization flags (`CMAKE_BUILD_TYPE`,
//!   `CMAKE_INTERPROCEDURAL_OPTIMIZATION`, `CMAKE_UNITY_BUILD`, `BUILD_SHARED_LIBS`,
//!   `CMAKE_COMPILE_WARNING_AS_ERROR`, `CMAKE_C_STANDARD`/`CMAKE_CXX_STANDARD`, `CMAKE_JOB_POOLS`,
//!   and sanitizer flags) while filtering out Kaon-exclusive options.

use crate::exec;
use crate::interp::Interp;
use crate::json::{self, Map, Value as Json};
use crate::util::*;
use crate::{State, is_agent_mode};
use std::collections::{BTreeMap, BTreeSet};

/// Returns true if `build` is a CMake-configured Ninja build directory (`CMakeCache.txt` + `build.ninja`).
pub fn is_cmake_build_dir(build: &str) -> bool {
    is_file(&join(build, "CMakeCache.txt")) && is_file(&join(build, "build.ninja"))
}

#[derive(Clone, Debug)]
pub struct CacheEntry {
    pub name: String,
    pub ty: String,
    pub value: String,
    pub description: String,
}

/// Parses `CMakeCache.txt` into structured entries with their preceding `//` help strings.
pub fn parse_cmake_cache(build: &str) -> Result<Vec<CacheEntry>, String> {
    let p = join(build, "CMakeCache.txt");
    let text = read(&p).map_err(|_| format!("{build} is missing {p}"))?;
    let mut entries = Vec::new();
    let mut desc = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            desc.clear();
            continue;
        }
        if let Some(comment) = line.strip_prefix("//") {
            let c = comment.trim();
            if !desc.is_empty() {
                desc.push(' ');
            }
            desc.push_str(c);
            continue;
        }
        if let Some((lhs, val)) = line.split_once('=')
            && let Some((name, ty)) = lhs.split_once(':')
        {
            entries.push(CacheEntry {
                name: name.trim().to_string(),
                ty: ty.trim().to_string(),
                value: val.trim().to_string(),
                description: std::mem::take(&mut desc),
            });
        } else {
            desc.clear();
        }
    }
    Ok(entries)
}

/// Reads the source directory from `CMakeCache.txt` (`CMAKE_HOME_DIRECTORY`).
pub fn load_cmake_source_dir(build: &str) -> Option<String> {
    let entries = parse_cmake_cache(build).ok()?;
    for e in &entries {
        if e.name == "CMAKE_HOME_DIRECTORY" && !e.value.is_empty() {
            return Some(normalize(&slashes(&e.value)));
        }
    }
    for e in &entries {
        if e.name.ends_with("_SOURCE_DIR") && e.ty == "STATIC" && !e.value.is_empty() {
            return Some(normalize(&slashes(&e.value)));
        }
    }
    None
}

fn is_cmake_user_option(name: &str) -> bool {
    !(name.starts_with("CMAKE_")
        || name.starts_with("CPACK_")
        || name.starts_with("CTEST_")
        || name.starts_with("FETCHCONTENT_")
        || name.starts_with("PKG_CONFIG_")
        || name.ends_with("_DIR")
        || name.ends_with("_EXECUTABLE")
        || name.ends_with("_LIBRARY")
        || name.ends_with("_INCLUDE_DIR"))
}

/// Reads `CMakeCache.txt` and normalizes visible options into Kaon's `options.json` schema.
pub fn load_cmake_options(build: &str) -> Result<Json, String> {
    let entries = parse_cmake_cache(build)?;
    let mut out = Vec::new();
    for e in entries {
        if e.ty == "INTERNAL" || e.ty == "STATIC" {
            continue;
        }
        out.push(json!({
            "name": e.name,
            "value": e.value,
            "description": e.description,
            "project": is_cmake_user_option(&e.name),
        }));
    }
    Ok(Json::Array(out))
}

/// Writes stateless CMake File API v1 query files so `cmake -G Ninja` emits structured JSON metadata.
pub fn write_file_api_queries(build: &str) {
    let qdir = join(build, ".cmake/api/v1/query/client-kaon");
    if mkdir(&qdir).is_ok() {
        for q in ["codemodel-v2", "cache-v2", "cmakeFiles-v1", "toolchains-v1"] {
            let _ = write_if_changed(&join(&qdir, q), "");
        }
    }
}

/// Reads CTest definitions from `CTestTestfile.cmake` (recursing into `subdirs(...)`)
/// and normalizes them into Kaon's `tests.json` schema.
pub fn load_cmake_tests(build: &str) -> Result<Json, String> {
    let cache = parse_cmake_cache(build).unwrap_or_default();
    let project = cache
        .iter()
        .find(|e| e.name == "CMAKE_PROJECT_NAME")
        .map(|e| e.value.clone())
        .unwrap_or_default();

    let mut raw_tests: Vec<(String, Vec<String>, String)> = Vec::new();
    let mut props: BTreeMap<String, CtestProps> = BTreeMap::new();
    let mut visited = BTreeSet::new();
    parse_ctest_dir(build, &mut raw_tests, &mut props, &mut visited);

    let mut tests = Vec::new();
    for (name, cmd, default_wd) in raw_tests {
        let p = props.get(&name);
        let workdir = p
            .and_then(|x| x.workdir.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or(default_wd);
        let suites: Vec<Json> = p
            .map(|x| x.labels.iter().map(|s| json!(s)).collect())
            .unwrap_or_default();
        let env: Vec<Json> = p
            .map(|x| x.env.iter().map(|(k, v)| json!([k, v])).collect())
            .unwrap_or_default();
        let timeout = p.and_then(|x| x.timeout).unwrap_or(30);
        let should_fail = p.is_some_and(|x| x.will_fail);
        let parallel = !p.is_some_and(|x| x.run_serial);
        tests.push(json!({
            "name": name,
            "suites": suites,
            "cmd": cmd,
            "env": env,
            "workdir": workdir,
            "timeout": timeout,
            "should_fail": should_fail,
            "parallel": parallel,
            "priority": 0,
            "is_benchmark": false,
        }));
    }

    Ok(json!({
        "project": project,
        "env": [],
        "setups": [],
        "tests": tests,
    }))
}

#[derive(Default)]
struct CtestProps {
    workdir: Option<String>,
    timeout: Option<i64>,
    will_fail: bool,
    run_serial: bool,
    labels: Vec<String>,
    env: Vec<(String, String)>,
}

fn parse_ctest_dir(
    dir: &str,
    tests: &mut Vec<(String, Vec<String>, String)>,
    props: &mut BTreeMap<String, CtestProps>,
    visited: &mut BTreeSet<String>,
) {
    let norm_dir = normalize(&slashes(dir));
    if !visited.insert(norm_dir.clone()) {
        return;
    }
    let path = join(&norm_dir, "CTestTestfile.cmake");
    let Ok(text) = read(&path) else { return };
    for (cmd, args) in parse_simple_cmake_calls(&text) {
        match cmd.as_str() {
            "add_test" if args.len() >= 2 => {
                // Handle both `add_test(NAME foo COMMAND bar ...)` and `add_test(foo bar ...)`
                if args[0] == "NAME" {
                    let mut name = String::new();
                    let mut c = Vec::new();
                    let mut i = 1;
                    while i < args.len() {
                        if i == 1 {
                            name = args[i].clone();
                        } else if args[i] == "COMMAND" {
                            c.extend(args[i + 1..].iter().cloned());
                            break;
                        }
                        i += 1;
                    }
                    if !name.is_empty() && !c.is_empty() {
                        tests.push((name, c, norm_dir.clone()));
                    }
                } else {
                    let name = args[0].clone();
                    let c = args[1..].to_vec();
                    tests.push((name, c, norm_dir.clone()));
                }
            }
            "set_tests_properties" if args.len() >= 4 => {
                if let Some(pos) = args.iter().position(|a| a == "PROPERTIES") {
                    let names = &args[..pos];
                    let kv = &args[pos + 1..];
                    let mut j = 0;
                    while j + 1 < kv.len() {
                        let k = kv[j].as_str();
                        let v = kv[j + 1].as_str();
                        for n in names {
                            let entry = props.entry(n.clone()).or_default();
                            match k {
                                "WORKING_DIRECTORY" => entry.workdir = Some(normalize(&slashes(v))),
                                "TIMEOUT" => {
                                    if let Ok(t) = v.parse::<f64>() {
                                        entry.timeout = Some(t.round() as i64);
                                    }
                                }
                                "WILL_FAIL" => {
                                    entry.will_fail = matches!(
                                        v.to_ascii_uppercase().as_str(),
                                        "1" | "ON" | "YES" | "TRUE"
                                    );
                                }
                                "RUN_SERIAL" => {
                                    entry.run_serial = matches!(
                                        v.to_ascii_uppercase().as_str(),
                                        "1" | "ON" | "YES" | "TRUE"
                                    );
                                }
                                "LABELS" => {
                                    for l in v.split(';').filter(|s| !s.is_empty()) {
                                        entry.labels.push(l.to_string());
                                    }
                                }
                                "ENVIRONMENT" => {
                                    for item in v.split(';').filter(|s| !s.is_empty()) {
                                        if let Some((ek, ev)) = item.split_once('=') {
                                            entry.env.push((ek.to_string(), ev.to_string()));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        j += 2;
                    }
                }
            }
            "subdirs" => {
                for sub in args {
                    let child = if is_abs(&sub) { sub } else { join(&norm_dir, &sub) };
                    parse_ctest_dir(&child, tests, props, visited);
                }
            }
            _ => {}
        }
    }
}

/// Lightweight parser for CMake function calls in generated `CTestTestfile.cmake` files.
fn parse_simple_cmake_calls(src: &str) -> Vec<(String, Vec<String>)> {
    let b = src.as_bytes();
    let n = b.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        if b[i] == b'#' {
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        let name = src[start..i].to_ascii_lowercase();
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n || b[i] != b'(' {
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        i += 1; // skip '('
        let mut args = Vec::new();
        while i < n {
            while i < n && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= n || b[i] == b')' {
                if i < n {
                    i += 1;
                }
                break;
            }
            if b[i] == b'#' {
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b[i] == b'"' {
                i += 1;
                let mut s = String::new();
                while i < n && b[i] != b'"' {
                    if b[i] == b'\\' && i + 1 < n {
                        i += 1;
                        match b[i] {
                            b'n' => s.push('\n'),
                            b't' => s.push('\t'),
                            b'r' => s.push('\r'),
                            c => s.push(c as char),
                        }
                    } else {
                        s.push(b[i] as char);
                    }
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
                args.push(s);
            } else if b[i] == b'[' && i + 1 < n && (b[i + 1] == b'=' || b[i + 1] == b'[') {
                // Bracket argument `[=[...]=]`
                let mut eq = 0usize;
                let mut j = i + 1;
                while j < n && b[j] == b'=' {
                    eq += 1;
                    j += 1;
                }
                if j < n && b[j] == b'[' {
                    let content_start = j + 1;
                    let close = format!("]{}]", "=".repeat(eq));
                    if let Some(rel) = src[content_start..].find(&close) {
                        args.push(src[content_start..content_start + rel].to_string());
                        i = content_start + rel + close.len();
                        continue;
                    }
                }
                // Fall back to unquoted token
                let ts = i;
                while i < n && !b[i].is_ascii_whitespace() && b[i] != b')' {
                    i += 1;
                }
                args.push(src[ts..i].to_string());
            } else {
                let ts = i;
                while i < n && !b[i].is_ascii_whitespace() && b[i] != b')' {
                    i += 1;
                }
                args.push(src[ts..i].to_string());
            }
        }
        if !name.is_empty() {
            out.push((name, args));
        }
    }
    out
}

/// Reads CMake introspection metadata into Kaon's `introspect.json` schema.
/// Prefers CMake File API (`.cmake/api/v1/reply/`), falling back seamlessly to
/// `CMakeCache.txt` + `compile_commands.json` + `build.ninja`.
pub fn load_cmake_introspect(build: &str) -> Result<Json, String> {
    if let Some(meta) = try_load_file_api_introspect(build) {
        return Ok(meta);
    }
    load_cmake_fallback_introspect(build)
}

fn try_load_file_api_introspect(build: &str) -> Option<Json> {
    let reply_dir = join(build, ".cmake/api/v1/reply");
    let rd = std::fs::read_dir(&reply_dir).ok()?;
    let mut indices: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with("index-") && name.ends_with(".json")).then_some(name)
        })
        .collect();
    indices.sort();
    let index_name = indices.last()?;
    let index: Json = json::from_str(&read(&join(&reply_dir, index_name)).ok()?).ok()?;
    let objects = index["objects"].as_array()?;

    let find_obj = |kind: &str| -> Option<Json> {
        let fname = objects
            .iter()
            .find(|o| o["kind"].as_str() == Some(kind))
            .and_then(|o| o["jsonFile"].as_str())?;
        json::from_str(&read(&join(&reply_dir, fname)).ok()?).ok()
    };

    let codemodel = find_obj("codemodel")?;
    let src_dir = codemodel["paths"]["source"]
        .as_str()
        .map(|s| normalize(&slashes(s)))
        .or_else(|| load_cmake_source_dir(build))
        .unwrap_or_default();

    let cfg = codemodel["configurations"].as_array()?.first()?;
    let proj_name = cfg["projects"]
        .as_array()
        .and_then(|p| p.first())
        .and_then(|p| p["name"].as_str())
        .unwrap_or_default()
        .to_string();
    let cache = parse_cmake_cache(build).unwrap_or_default();
    let proj_version = cache
        .iter()
        .find(|e| e.name == "CMAKE_PROJECT_VERSION")
        .map(|e| e.value.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "undefined".to_string());

    let mut targets = Vec::new();
    let mut custom_targets = Vec::new();

    for tref in cfg["targets"].as_array().into_iter().flatten() {
        let Some(tf) = tref["jsonFile"].as_str() else { continue };
        let Ok(ttext) = read(&join(&reply_dir, tf)) else { continue };
        let Ok(t) = json::from_str::<Json>(&ttext) else { continue };

        let name = t["name"].as_str().unwrap_or_default().to_string();
        let raw_ty = t["type"].as_str().unwrap_or_default();
        let ty = match raw_ty {
            "EXECUTABLE" => "executable",
            "STATIC_LIBRARY" => "static library",
            "SHARED_LIBRARY" => "shared library",
            "MODULE_LIBRARY" => "shared module",
            _ => "custom",
        };
        let artifacts: Vec<String> = t["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["path"].as_str().map(|p| normalize(&slashes(p))))
            .collect();
        let id = artifacts.first().cloned().unwrap_or_else(|| name.clone());
        let full_filenames: Vec<String> = artifacts
            .iter()
            .map(|a| if is_abs(a) { a.clone() } else { join(build, a) })
            .collect();

        if ty == "custom" {
            custom_targets.push(json!({
                "name": name,
                "id": id,
                "type": "custom",
                "outputs": artifacts,
                "depends_on": [],
                "build_by_default": true,
                "run_only": artifacts.is_empty(),
            }));
            continue;
        }

        let mut sources = Vec::new();
        for s in t["sources"].as_array().into_iter().flatten() {
            if let Some(sp) = s["path"].as_str() {
                let norm = normalize(&slashes(sp));
                let full = if is_abs(&norm) || src_dir.is_empty() {
                    norm
                } else {
                    normalize(&join(&src_dir, &norm))
                };
                sources.push(full);
            }
        }
        let mut inc_count = 0usize;
        let mut unity_eligible = 0usize;
        for cg in t["compileGroups"].as_array().into_iter().flatten() {
            inc_count += cg["includes"].as_array().map_or(0, Vec::len);
            let lang = cg["language"].as_str().unwrap_or_default();
            if matches!(lang, "C" | "CXX" | "OBJC" | "OBJCXX") {
                unity_eligible += cg["sourceIndexes"].as_array().map_or(0, Vec::len);
            }
        }
        let subdir = t["paths"]["source"]
            .as_str()
            .map(|s| {
                let s = normalize(&slashes(s));
                if s == "." { String::new() } else { s }
            })
            .unwrap_or_default();

        targets.push(json!({
            "name": name,
            "id": id,
            "type": ty,
            "filename": full_filenames,
            "sources": sources,
            "subdir": subdir,
            "subproject": "",
            "build_by_default": true,
            "is_rust": false,
            "source_count": sources.len() as i64,
            "unity_eligible": unity_eligible as i64,
            "object_count": sources.len() as i64,
            "header_dep_count": 0,
            "include_dir_count": inc_count as i64,
            "link_with": [],
            "link_whole": [],
            "extracted_from": [],
            "generated_from": [],
        }));
    }

    let mut host_compilers = Map::new();
    if let Some(tc) = find_obj("toolchains") {
        for item in tc["toolchains"].as_array().into_iter().flatten() {
            let lang = match item["language"].as_str().unwrap_or_default() {
                "C" => "c",
                "CXX" => "cpp",
                "OBJC" => "objc",
                "OBJCXX" => "objcpp",
                other => other,
            };
            let comp = &item["compiler"];
            host_compilers.insert(
                lang.to_string(),
                json!({
                    "id": comp["id"].as_str().unwrap_or_default(),
                    "version": comp["version"].as_str().unwrap_or_default(),
                    "cmd": comp["path"].as_str().map(|p| vec![p.to_string()]).unwrap_or_default(),
                }),
            );
        }
    }

    let mut buildsystem_files: Vec<Json> = Vec::new();
    if let Some(cf) = find_obj("cmakeFiles") {
        for inp in cf["inputs"].as_array().into_iter().flatten() {
            if inp["isCMake"] == true || inp["isExternal"] == true {
                continue;
            }
            if let Some(p) = inp["path"].as_str() {
                let norm = normalize(&slashes(p));
                let full = if is_abs(&norm) || src_dir.is_empty() {
                    norm
                } else {
                    normalize(&join(&src_dir, &norm))
                };
                buildsystem_files.push(json!(full));
            }
        }
    }

    Some(json!({
        "projectinfo": {
            "descriptive_name": proj_name,
            "version": proj_version,
            "subproject_dir": "",
            "subprojects": [],
        },
        "targets": targets,
        "custom_targets": custom_targets,
        "dependencies": [],
        "compilers": {
            "host": Json::Object(host_compilers),
            "build": Json::Object(Map::new()),
        },
        "buildsystem_files": buildsystem_files,
    }))
}

fn load_cmake_fallback_introspect(build: &str) -> Result<Json, String> {
    let cache = parse_cmake_cache(build)?;
    let get = |k: &str| cache.iter().find(|e| e.name == k).map(|e| e.value.as_str()).unwrap_or_default();
    let src_dir = load_cmake_source_dir(build).unwrap_or_default();
    let proj_name = get("CMAKE_PROJECT_NAME").to_string();
    let proj_version = {
        let v = get("CMAKE_PROJECT_VERSION");
        if v.is_empty() { "undefined".to_string() } else { v.to_string() }
    };

    let mut host_compilers = Map::new();
    for (lang, key) in [("c", "CMAKE_C_COMPILER"), ("cpp", "CMAKE_CXX_COMPILER")] {
        let path = get(key);
        if !path.is_empty() {
            host_compilers.insert(
                lang.to_string(),
                json!({
                    "id": stem(&slashes(path)),
                    "version": "",
                    "cmd": [path],
                }),
            );
        }
    }

    let mut sources: Vec<String> = Vec::new();
    if let Ok(cc_text) = read(&join(build, "compile_commands.json"))
        && let Ok(cc_json) = json::from_str::<Json>(&cc_text)
    {
        for entry in cc_json.as_array().into_iter().flatten() {
            if let Some(f) = entry["file"].as_str() {
                sources.push(normalize(&slashes(f)));
            }
        }
    }
    sources.sort();
    sources.dedup();

    let mut targets = Vec::new();
    if let Ok(graph) = exec::load_graph(build) {
        for edge in &graph.edges {
            let Some(out) = edge.outputs.first() else { continue };
            let r = edge.rule.as_str();
            let ty = if r.contains("EXECUTABLE_LINKER") {
                "executable"
            } else if r.contains("STATIC_LIBRARY_LINKER") {
                "static library"
            } else if r.contains("SHARED_LIBRARY_LINKER") {
                "shared library"
            } else if r.contains("MODULE_LIBRARY_LINKER") {
                "shared module"
            } else {
                continue;
            };
            targets.push(json!({
                "name": stem(out),
                "id": out,
                "type": ty,
                "filename": [join(build, out)],
                "sources": if targets.is_empty() { sources.clone() } else { Vec::<String>::new() },
                "subdir": "",
                "subproject": "",
                "build_by_default": true,
                "is_rust": false,
                "source_count": edge.inputs.len() as i64,
                "unity_eligible": edge.inputs.len() as i64,
                "object_count": edge.inputs.len() as i64,
                "header_dep_count": 0,
                "include_dir_count": 0,
                "link_with": [],
                "link_whole": [],
                "extracted_from": [],
                "generated_from": [],
            }));
        }
    }

    let mut buildsystem_files: Vec<Json> = Vec::new();
    if !src_dir.is_empty() && is_file(&join(&src_dir, "CMakeLists.txt")) {
        buildsystem_files.push(json!(join(&src_dir, "CMakeLists.txt")));
    }

    Ok(json!({
        "projectinfo": {
            "descriptive_name": proj_name,
            "version": proj_version,
            "subproject_dir": "",
            "subprojects": [],
        },
        "targets": targets,
        "custom_targets": [],
        "dependencies": [],
        "compilers": {
            "host": Json::Object(host_compilers),
            "build": Json::Object(Map::new()),
        },
        "buildsystem_files": buildsystem_files,
    }))
}

/// Strips a CMake typed-cache suffix (`:BOOL`, `:STRING`, `:PATH`, `:FILEPATH`, `:INTERNAL`,
/// `:STATIC`, `:UNINITIALIZED`) from a `-D` option key without touching Meson `subproject:option` keys.
pub fn strip_cmake_type(key: &str) -> (&str, Option<&str>) {
    if let Some((name, ty)) = key.rsplit_once(':')
        && matches!(
            ty,
            "BOOL" | "FILEPATH" | "PATH" | "STRING" | "INTERNAL" | "STATIC" | "UNINITIALIZED"
        )
    {
        return (name, Some(ty));
    }
    (key, None)
}

/// Maps LLVM's `LLVM_USE_SANITIZER` value (e.g. `Address;Undefined`, `MemoryWithOrigins`, `HWAddress`, `DataFlow`) to Kaon's `b_sanitize`.
pub fn map_llvm_sanitizer_to_kaon(val: &str) -> Option<String> {
    let mut parts = Vec::new();
    for item in val.split([';', ',']).map(str::trim).filter(|s| !s.is_empty()) {
        let mapped = match item.to_ascii_lowercase().as_str() {
            "address" => "address",
            "hwaddress" => "hwaddress",
            "undefined" => "undefined",
            "thread" => "thread",
            "memory" | "memorywithorigins" => "memory",
            "dataflow" => "dataflow",
            "leaks" | "leak" => "leak",
            _ => continue,
        };
        if !parts.contains(&mapped) {
            parts.push(mapped);
        }
    }
    if parts.is_empty() { None } else { Some(parts.join(",")) }
}

/// Maps Kaon's `b_sanitize` value (e.g. `address,undefined`) to LLVM's `LLVM_USE_SANITIZER` format.
pub fn map_kaon_sanitizer_to_llvm(val: &str) -> Option<String> {
    let mut parts = Vec::new();
    for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let mapped = match item.to_ascii_lowercase().as_str() {
            "address" => "Address",
            "hwaddress" => "HWAddress",
            "undefined" => "Undefined",
            "thread" => "Thread",
            "memory" => "Memory",
            "dataflow" => "DataFlow",
            "leak" | "leaks" => "Leaks",
            _ => continue,
        };
        if !parts.contains(&mapped) {
            parts.push(mapped);
        }
    }
    if parts.is_empty() { None } else { Some(parts.join(";")) }
}

fn is_llvm_like_project(src: &str, opts: &BTreeMap<String, String>) -> bool {
    opts.keys().any(|k| strip_cmake_type(k).0.starts_with("LLVM_"))
        || is_file(&join(src, "cmake/modules/AddLLVM.cmake"))
        || is_file(&join(src, "llvm/CMakeLists.txt"))
}

fn is_kaon_only_for_cmake(name: &str) -> bool {
    matches!(
        name,
        "b_target"
            | "b_stdlib"
            | "b_symbols"
            | "b_runtimes"
            | "b_libcxx_hardening"
            | "b_libcxx_abi"
            | "b_pgo_dir"
            | "auto_features"
            | "warning_level"
            | "optimization"
            | "debug"
            | "b_lundef"
            | "b_lto_mode"
    )
}

fn std_number(val: &str) -> Option<&str> {
    let digits = val.trim_start_matches(|c: char| !c.is_ascii_digit());
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(digits)
    } else {
        None
    }
}

fn is_truthy_opt(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1")
}

/// Translates Kaon options, profiles, and advanced LLVM/CMake cache flags into
/// CMake-compatible `-C` / `-D` arguments. Returns `(cmake_args, skipped_kaon_only_options)`.
pub fn forward_compatible_options(state: &State, i: &Interp) -> (Vec<String>, Vec<String>) {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for key in [
        "buildtype",
        "b_lto",
        "b_lto_mode",
        "b_ndebug",
        "b_sanitize",
        "b_pgo",
        "cpp_eh",
        "cpp_rtti",
        "unity",
        "unity_size",
        "default_library",
        "werror",
        "c_std",
        "cpp_std",
        "backend_max_links",
    ] {
        if let Some(v) = i.opts.given.get(key) {
            merged.insert(key.to_string(), v.clone());
        }
    }
    for (k, v) in &state.options {
        merged.insert(k.clone(), v.clone());
    }

    let is_llvm = is_llvm_like_project(&state.src, &merged);
    let has_key = |target: &str| merged.keys().any(|k| strip_cmake_type(k).0 == target);
    let lto_mode = merged.get("b_lto_mode").map(String::as_str).unwrap_or("default").to_string();

    let mut preload_args: Vec<String> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut extra_c_flags: Vec<String> = Vec::new();
    let mut extra_cxx_flags: Vec<String> = Vec::new();
    let mut extra_link_flags: Vec<String> = Vec::new();
    let mut user_c_flags: Option<String> = None;
    let mut user_cxx_flags: Option<String> = None;
    let mut user_exe_link_flags: Option<String> = None;
    let mut user_shared_link_flags: Option<String> = None;

    for (raw_k, v) in &merged {
        let (k, ty) = strip_cmake_type(raw_k);
        if is_kaon_only_for_cmake(k) {
            skipped.push(raw_k.clone());
            continue;
        }
        match k {
            "CMAKE_INITIAL_CACHE" | "KAON_CMAKE_INITIAL_CACHE" => {
                for f in v.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    preload_args.push("-C".into());
                    preload_args.push(f.to_string());
                }
            }
            "buildtype" => {
                // Handled by CMAKE_BUILD_TYPE in run_bridge.
            }
            "b_lto" => {
                let on = is_truthy_opt(v);
                args.push(format!("-DCMAKE_INTERPROCEDURAL_OPTIMIZATION={}", if on { "ON" } else { "OFF" }));
                if is_llvm && !has_key("LLVM_ENABLE_LTO") {
                    let llvm_lto = if !on {
                        "Off"
                    } else if lto_mode == "full" {
                        "Full"
                    } else {
                        "Thin"
                    };
                    args.push(format!("-DLLVM_ENABLE_LTO={llvm_lto}"));
                }
            }
            "b_pgo" => {
                if is_llvm && v == "generate" && !has_key("LLVM_BUILD_INSTRUMENTED") {
                    args.push("-DLLVM_BUILD_INSTRUMENTED=IR".into());
                } else if v != "off" {
                    skipped.push(raw_k.clone());
                }
            }
            "default_library" => match v.as_str() {
                "shared" => args.push("-DBUILD_SHARED_LIBS=ON".into()),
                "static" => args.push("-DBUILD_SHARED_LIBS=OFF".into()),
                _ => {}
            },
            "werror" => {
                let on = is_truthy_opt(v);
                args.push(format!("-DCMAKE_COMPILE_WARNING_AS_ERROR={}", if on { "ON" } else { "OFF" }));
                if is_llvm && !has_key("LLVM_ENABLE_WERROR") {
                    args.push(format!("-DLLVM_ENABLE_WERROR={}", if on { "ON" } else { "OFF" }));
                }
            }
            "b_coverage" => {
                if is_llvm && is_truthy_opt(v) && !has_key("LLVM_BUILD_INSTRUMENTED_COVERAGE") {
                    args.push("-DLLVM_BUILD_INSTRUMENTED_COVERAGE=ON".into());
                }
            }
            "unity" => match v.as_str() {
                "on" => args.push("-DCMAKE_UNITY_BUILD=ON".into()),
                "off" | "smart" => args.push("-DCMAKE_UNITY_BUILD=OFF".into()),
                _ => {}
            },
            "unity_size" => {
                if v.parse::<u32>().is_ok() {
                    args.push(format!("-DCMAKE_UNITY_BUILD_BATCH_SIZE={v}"));
                }
            }
            "c_std" => {
                if let Some(num) = std_number(v) {
                    args.push(format!("-DCMAKE_C_STANDARD={num}"));
                    args.push(format!("-DCMAKE_C_EXTENSIONS={}", if v.starts_with("gnu") { "ON" } else { "OFF" }));
                }
            }
            "cpp_std" => {
                if let Some(num) = std_number(v) {
                    args.push(format!("-DCMAKE_CXX_STANDARD={num}"));
                    args.push(format!("-DCMAKE_CXX_EXTENSIONS={}", if v.starts_with("gnu") { "ON" } else { "OFF" }));
                }
            }
            "cpp_eh" => {
                if v == "none" {
                    if is_llvm && !has_key("LLVM_ENABLE_EH") {
                        args.push("-DLLVM_ENABLE_EH=OFF".into());
                    } else {
                        extra_cxx_flags.push("-fno-exceptions".into());
                    }
                }
            }
            "cpp_rtti" => {
                if !is_truthy_opt(v) {
                    if is_llvm && !has_key("LLVM_ENABLE_RTTI") {
                        args.push("-DLLVM_ENABLE_RTTI=OFF".into());
                    } else {
                        extra_cxx_flags.push("-fno-rtti".into());
                    }
                }
            }
            "backend_max_links" => {
                if let Ok(n) = v.parse::<u32>()
                    && n > 0
                {
                    if !has_key("CMAKE_JOB_POOLS") {
                        args.push(format!("-DCMAKE_JOB_POOLS=link={n}"));
                    }
                    if !has_key("CMAKE_JOB_POOL_LINK") {
                        args.push("-DCMAKE_JOB_POOL_LINK=link".into());
                    }
                    if is_llvm && !has_key("LLVM_PARALLEL_LINK_JOBS") {
                        args.push(format!("-DLLVM_PARALLEL_LINK_JOBS={n}"));
                    }
                }
            }
            "b_ndebug" => {
                let on = is_truthy_opt(v);
                if is_llvm && !has_key("LLVM_ENABLE_ASSERTIONS") {
                    args.push(format!("-DLLVM_ENABLE_ASSERTIONS={}", if on { "OFF" } else { "ON" }));
                } else if on {
                    extra_c_flags.push("-DNDEBUG".into());
                    extra_cxx_flags.push("-DNDEBUG".into());
                }
            }
            "b_sanitize" => {
                if !v.is_empty() && v != "none" {
                    if is_llvm && !has_key("LLVM_USE_SANITIZER") {
                        if let Some(llvm_san) = map_kaon_sanitizer_to_llvm(v) {
                            args.push(format!("-DLLVM_USE_SANITIZER={llvm_san}"));
                        }
                    } else {
                        let flag = format!("-fsanitize={v}");
                        extra_c_flags.push(flag.clone());
                        extra_cxx_flags.push(flag.clone());
                        extra_link_flags.push(flag);
                    }
                }
            }
            "CMAKE_C_FLAGS" => user_c_flags = Some(v.clone()),
            "CMAKE_CXX_FLAGS" => user_cxx_flags = Some(v.clone()),
            "CMAKE_EXE_LINKER_FLAGS" => user_exe_link_flags = Some(v.clone()),
            "CMAKE_SHARED_LINKER_FLAGS" => user_shared_link_flags = Some(v.clone()),
            _ => {
                if let Some(t) = ty {
                    args.push(format!("-D{k}:{t}={v}"));
                } else {
                    args.push(format!("-D{k}={v}"));
                }
            }
        }
    }

    let merge_flags = |base: Option<String>, extra: &[String]| -> Option<String> {
        let mut parts: Vec<String> = base.into_iter().filter(|s| !s.is_empty()).collect();
        parts.extend(extra.iter().cloned());
        if parts.is_empty() { None } else { Some(parts.join(" ")) }
    };
    if let Some(f) = merge_flags(user_c_flags, &extra_c_flags) {
        args.push(format!("-DCMAKE_C_FLAGS={f}"));
    }
    if let Some(f) = merge_flags(user_cxx_flags, &extra_cxx_flags) {
        args.push(format!("-DCMAKE_CXX_FLAGS={f}"));
    }
    if let Some(f) = merge_flags(user_exe_link_flags, &extra_link_flags) {
        args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={f}"));
    }
    if let Some(f) = merge_flags(user_shared_link_flags, &extra_link_flags) {
        args.push(format!("-DCMAKE_SHARED_LINKER_FLAGS={f}"));
    }

    preload_args.extend(args);
    (preload_args, skipped)
}

/// Applies `-C`, `-U`, and `-D` option updates to an existing CMake build directory via `cmake`,
/// refreshes File API queries, and pre-warms Kaon's `.kaon_graph` snapshot.
pub fn reconfigure_cmake_build(
    build: &str,
    changes: &BTreeMap<String, String>,
    undefines: &[String],
) -> Result<(), String> {
    let cmake = which("cmake")
        .ok_or_else(|| "modifying options in a CMake build directory requires `cmake` in PATH".to_string())?;
    write_file_api_queries(build);
    let mut cmd = vec![cmake];
    for (raw_k, v) in changes {
        let (k, _) = strip_cmake_type(raw_k);
        if matches!(k, "CMAKE_INITIAL_CACHE" | "KAON_CMAKE_INITIAL_CACHE") && !v.is_empty() {
            for f in v.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                cmd.push("-C".into());
                cmd.push(f.to_string());
            }
        }
    }
    for u in undefines {
        cmd.push(format!("-U{u}"));
    }
    cmd.push(build.to_string());
    for (raw_k, v) in changes {
        let (k, ty) = strip_cmake_type(raw_k);
        if is_kaon_only_for_cmake(k) || matches!(k, "CMAKE_INITIAL_CACHE" | "KAON_CMAKE_INITIAL_CACHE") {
            continue;
        }
        match k {
            "buildtype" => {
                let bt = match v.as_str() {
                    "debug" => "Debug",
                    "debugoptimized" => "RelWithDebInfo",
                    "minsize" => "MinSizeRel",
                    _ => "Release",
                };
                cmd.push(format!("-DCMAKE_BUILD_TYPE={bt}"));
            }
            "b_lto" => {
                let on = is_truthy_opt(v);
                cmd.push(format!("-DCMAKE_INTERPROCEDURAL_OPTIMIZATION={}", if on { "ON" } else { "OFF" }));
            }
            "default_library" => match v.as_str() {
                "shared" => cmd.push("-DBUILD_SHARED_LIBS=ON".into()),
                "static" => cmd.push("-DBUILD_SHARED_LIBS=OFF".into()),
                _ => {}
            },
            "unity" => match v.as_str() {
                "on" => cmd.push("-DCMAKE_UNITY_BUILD=ON".into()),
                "off" | "smart" => cmd.push("-DCMAKE_UNITY_BUILD=OFF".into()),
                _ => {}
            },
            "unity_size" => {
                if v.parse::<u32>().is_ok() {
                    cmd.push(format!("-DCMAKE_UNITY_BUILD_BATCH_SIZE={v}"));
                }
            }
            "werror" => {
                let on = is_truthy_opt(v);
                cmd.push(format!("-DCMAKE_COMPILE_WARNING_AS_ERROR={}", if on { "ON" } else { "OFF" }));
            }
            "backend_max_links" => {
                if let Ok(n) = v.parse::<u32>()
                    && n > 0
                {
                    cmd.push(format!("-DCMAKE_JOB_POOLS=link={n}"));
                    cmd.push("-DCMAKE_JOB_POOL_LINK=link".into());
                }
            }
            _ => {
                if let Some(t) = ty {
                    cmd.push(format!("-D{k}:{t}={v}"));
                } else {
                    cmd.push(format!("-D{k}={v}"));
                }
            }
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
        return Err(format!("cmake reconfigure failed with exit code {}", out.code));
    }
    let _ = std::fs::remove_file(format!("{build}/.kaon_graph"));
    let _ = exec::load_graph(build);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_dir(tag: &str) -> String {
        static N: AtomicUsize = AtomicUsize::new(0);
        let id = N.fetch_add(1, Ordering::Relaxed);
        let d = slashes(
            &std::env::temp_dir()
                .join(format!("kaon_cmake_compat_{tag}_{}_{id}", std::process::id()))
                .to_string_lossy(),
        );
        let _ = std::fs::remove_dir_all(&d);
        mkdir(&d).unwrap();
        d
    }

    #[test]
    fn cmake_build_dir_cache_ctest_and_fallback_introspect() {
        let root = tmp_dir("cache");
        let src = join(&root, "src");
        let build = join(&root, "build");
        mkdir(&src).unwrap();
        mkdir(&build).unwrap();

        std::fs::write(join(&src, "CMakeLists.txt"), "cmake_minimum_required(VERSION 3.20)\nproject(cdemo VERSION 2.0)\n").unwrap();
        std::fs::write(
            join(&build, "build.ninja"),
            "rule CXX_EXECUTABLE_LINKER__app_\n  command = clang++ $in -o $out\nbuild app: CXX_EXECUTABLE_LINKER__app_ main.o\nbuild all: phony app\ndefault all\n",
        )
        .unwrap();
        std::fs::write(
            join(&build, "CMakeCache.txt"),
            format!(
                "//Source directory\nCMAKE_HOME_DIRECTORY:INTERNAL={src}\n\
                 //Project name\nCMAKE_PROJECT_NAME:STATIC=cdemo\n\
                 //Project version\nCMAKE_PROJECT_VERSION:STATIC=2.0\n\
                 //Build type\nCMAKE_BUILD_TYPE:STRING=Release\n\
                 //Enable SIMD acceleration\nENABLE_SIMD:BOOL=ON\n"
            ),
        )
        .unwrap();
        std::fs::write(
            join(&build, "CTestTestfile.cmake"),
            format!(
                "add_test(smoke \"{build}/app\" \"--check\")\n\
                 set_tests_properties(smoke PROPERTIES LABELS \"unit;fast\" TIMEOUT \"12\" ENVIRONMENT \"A=1;B=2\")\n"
            ),
        )
        .unwrap();

        assert!(is_cmake_build_dir(&build));
        assert_eq!(load_cmake_source_dir(&build).as_deref(), Some(normalize(&src).as_str()));

        let opts = load_cmake_options(&build).unwrap();
        let arr = opts.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"].as_str(), Some("CMAKE_BUILD_TYPE"));
        assert_eq!(arr[0]["project"].as_bool(), Some(false));
        assert_eq!(arr[1]["name"].as_str(), Some("ENABLE_SIMD"));
        assert_eq!(arr[1]["project"].as_bool(), Some(true));

        let tests = load_cmake_tests(&build).unwrap();
        assert_eq!(tests["project"].as_str(), Some("cdemo"));
        let t_arr = tests["tests"].as_array().unwrap();
        assert_eq!(t_arr.len(), 1);
        assert_eq!(t_arr[0]["name"].as_str(), Some("smoke"));
        assert_eq!(t_arr[0]["timeout"].as_i64(), Some(12));
        assert_eq!(t_arr[0]["suites"].as_array().unwrap().len(), 2);

        let meta = load_cmake_introspect(&build).unwrap();
        assert_eq!(meta["projectinfo"]["descriptive_name"].as_str(), Some("cdemo"));
        assert_eq!(meta["targets"].as_array().unwrap().len(), 1);
        assert_eq!(meta["targets"][0]["id"].as_str(), Some("app"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cmake_file_api_introspect_reads_codemodel_and_toolchains() {
        let root = tmp_dir("fileapi");
        let src = join(&root, "src");
        let build = join(&root, "build");
        let reply = join(&build, ".cmake/api/v1/reply");
        mkdir(&src).unwrap();
        mkdir(&reply).unwrap();

        std::fs::write(join(&build, "build.ninja"), "build all: phony\ndefault all\n").unwrap();
        std::fs::write(join(&build, "CMakeCache.txt"), format!("CMAKE_HOME_DIRECTORY:INTERNAL={src}\nCMAKE_PROJECT_VERSION:STATIC=3.1\n")).unwrap();
        std::fs::write(
            join(&reply, "index-2026-01-01T00-00-00-0000.json"),
            r#"{"objects": [
                {"kind": "codemodel", "jsonFile": "codemodel-v2-abc.json"},
                {"kind": "toolchains", "jsonFile": "toolchains-v1-abc.json"},
                {"kind": "cmakeFiles", "jsonFile": "cmakeFiles-v1-abc.json"}
            ]}"#,
        )
        .unwrap();
        std::fs::write(
            join(&reply, "codemodel-v2-abc.json"),
            format!(
                r#"{{"paths": {{"source": "{src}", "build": "{build}"}},
                     "configurations": [{{"projects": [{{"name": "fapi"}}],
                     "targets": [{{"name": "demo", "jsonFile": "target-demo.json"}}]}}]}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            join(&reply, "target-demo.json"),
            r#"{"name": "demo", "type": "EXECUTABLE", "artifacts": [{"path": "demo"}],
                "paths": {"source": "."},
                "sources": [{"path": "main.cpp"}],
                "compileGroups": [{"language": "CXX", "includes": [{"path": "include"}], "sourceIndexes": [0]}]}"#,
        )
        .unwrap();
        std::fs::write(
            join(&reply, "toolchains-v1-abc.json"),
            r#"{"toolchains": [{"language": "CXX", "compiler": {"id": "Clang", "version": "20.1", "path": "/usr/bin/clang++"}}]}"#,
        )
        .unwrap();
        std::fs::write(
            join(&reply, "cmakeFiles-v1-abc.json"),
            r#"{"inputs": [{"path": "CMakeLists.txt", "isCMake": false, "isExternal": false}]}"#,
        )
        .unwrap();

        let meta = load_cmake_introspect(&build).unwrap();
        assert_eq!(meta["projectinfo"]["descriptive_name"].as_str(), Some("fapi"));
        assert_eq!(meta["projectinfo"]["version"].as_str(), Some("3.1"));
        assert_eq!(meta["targets"].as_array().unwrap().len(), 1);
        assert_eq!(meta["targets"][0]["name"].as_str(), Some("demo"));
        assert_eq!(meta["targets"][0]["unity_eligible"].as_i64(), Some(1));
        assert_eq!(meta["compilers"]["host"]["cpp"]["id"].as_str(), Some("Clang"));
        assert_eq!(meta["buildsystem_files"].as_array().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn llvm_typed_options_and_sanitizer_mapping() {
        assert_eq!(strip_cmake_type("LLVM_ENABLE_LTO:STRING"), ("LLVM_ENABLE_LTO", Some("STRING")));
        assert_eq!(strip_cmake_type("LLVM_ENABLE_ASSERTIONS:BOOL"), ("LLVM_ENABLE_ASSERTIONS", Some("BOOL")));
        assert_eq!(strip_cmake_type("subproj:feature"), ("subproj:feature", None));
        assert_eq!(strip_cmake_type("CMAKE_BUILD_TYPE"), ("CMAKE_BUILD_TYPE", None));

        assert_eq!(
            map_llvm_sanitizer_to_kaon("Address;Undefined"),
            Some("address,undefined".to_string())
        );
        assert_eq!(
            map_llvm_sanitizer_to_kaon("MemoryWithOrigins;Leaks;HWAddress;DataFlow"),
            Some("memory,leak,hwaddress,dataflow".to_string())
        );
        assert_eq!(
            map_kaon_sanitizer_to_llvm("address,undefined,hwaddress"),
            Some("Address;Undefined;HWAddress".to_string())
        );
        assert_eq!(map_kaon_sanitizer_to_llvm("none"), None);
    }
}
