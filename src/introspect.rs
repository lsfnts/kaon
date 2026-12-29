//! Build introspection (`kaon introspect`), dependency graph (`kaon graph`),
//! and critical-path / bottleneck analyzer (`kaon analyze`).

use crate::interp::{Interp, R};
use crate::json;
use crate::json::{Map, Value as Json};
use crate::toolchain::lang_of;
use crate::util::*;
use crate::value::{AnyTarget, Kind, Target, Value};
use crate::{paint, value_of};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

fn kind_str(k: Kind) -> &'static str {
    match k {
        Kind::Executable => "executable",
        Kind::Static => "static library",
        Kind::Shared => "shared library",
        Kind::Module => "shared module",
    }
}

/// Writes structured introspection and dependency-graph metadata to `kaon-private/introspect.json`.
pub fn write_metadata(i: &Interp, objects: &HashMap<*const Target, Rc<Vec<String>>>) -> R<()> {
    let mut targets = Vec::new();
    let mut custom_targets = Vec::new();
    let mut out_to_id: HashMap<String, String> = HashMap::new();

    for t in &i.targets {
        match t {
            AnyTarget::Build(t) => {
                out_to_id.insert(t.output(), t.output());
            }
            AnyTarget::Custom(c) => {
                let id = if c.run_only { c.name.clone() } else { c.output(0) };
                for idx in 0..c.outputs.len() {
                    let o = if c.run_only { c.name.clone() } else { c.output(idx) };
                    out_to_id.insert(o, id.clone());
                }
            }
        }
    }

    for t in &i.targets {
        match t {
            AnyTarget::Build(t) => {
                let id = t.output();
                let obj_count = objects.get(&Rc::as_ptr(t)).map_or(0, |o| o.len());
                let unity_eligible = if t.rust.is_some() {
                    0
                } else {
                    t.sources
                        .iter()
                        .filter(|f| matches!(lang_of(&f.path), Some("c" | "cpp" | "objc" | "objcpp")))
                        .count()
                };
                let mut header_deps = 0usize;
                let mut gen_from: BTreeSet<String> = BTreeSet::new();
                for (c, only) in &t.generated {
                    let cid = if c.run_only { c.name.clone() } else { c.output(0) };
                    gen_from.insert(cid);
                    for idx in (0..c.outputs.len()).filter(|idx| only.is_none_or(|o| o == *idx)) {
                        let o = c.output(idx);
                        if lang_of(&o).is_none()
                            && !crate::toolchain::is_object(&o)
                            && !crate::toolchain::is_library(&o)
                        {
                            header_deps += 1;
                        }
                    }
                }
                let link_with: Vec<String> = t.link_with.iter().map(|l| l.output()).collect();
                let link_whole: Vec<String> = t.link_whole.iter().map(|l| l.output()).collect();
                let extracted_from: Vec<String> = t.extracted.iter().map(|(o, _)| o.output()).collect();
                let sources: Vec<String> = t
                    .sources
                    .iter()
                    .map(|f| normalize(&join(if f.built { &i.build } else { &i.src }, &f.path)))
                    .collect();
                let mut inc_count = 0usize;
                for inc in &t.include_dirs {
                    inc_count += inc.dirs.len();
                }
                targets.push(json!({
                    "name": t.name,
                    "id": id,
                    "type": kind_str(t.kind),
                    "filename": [join(&i.build, &t.output())],
                    "sources": sources,
                    "subdir": t.subdir,
                    "subproject": t.subproject,
                    "build_by_default": t.build_by_default,
                    "is_rust": t.rust.is_some(),
                    "source_count": t.sources.len(),
                    "unity_eligible": unity_eligible,
                    "object_count": obj_count,
                    "header_dep_count": header_deps,
                    "include_dir_count": inc_count,
                    "link_with": link_with,
                    "link_whole": link_whole,
                    "extracted_from": extracted_from,
                    "generated_from": gen_from.into_iter().collect::<Vec<_>>(),
                }));
            }
            AnyTarget::Custom(c) => {
                let id = if c.run_only { c.name.clone() } else { c.output(0) };
                let outs: Vec<String> = if c.run_only {
                    vec![c.name.clone()]
                } else {
                    (0..c.outputs.len()).map(|idx| c.output(idx)).collect()
                };
                let mut deps_on: BTreeSet<String> = BTreeSet::new();
                for v in c.inputs.iter().chain(&c.depends).chain(&c.command) {
                    match v {
                        Value::Target(t) => {
                            deps_on.insert(t.output());
                        }
                        Value::BothLibs(b) => {
                            deps_on.insert(b.shared.output());
                        }
                        Value::Custom(other) => {
                            deps_on.insert(if other.run_only { other.name.clone() } else { other.output(0) });
                        }
                        Value::CustomIndex(other, _) => {
                            deps_on.insert(if other.run_only { other.name.clone() } else { other.output(0) });
                        }
                        _ => {}
                    }
                }
                custom_targets.push(json!({
                    "name": c.name,
                    "id": id,
                    "type": if c.run_only { "run" } else { "custom" },
                    "subdir": c.subdir,
                    "outputs": outs,
                    "build_by_default": c.build_by_default,
                    "run_only": c.run_only,
                    "depends_on": deps_on.into_iter().collect::<Vec<_>>(),
                }));
            }
        }
    }

    let mut deps = Vec::new();
    let mut seen_deps: HashSet<String> = HashSet::new();
    for (name, d) in &i.dep_cache {
        if d.found && seen_deps.insert(name.clone()) {
            deps.push(json!({
                "name": d.name,
                "version": d.version,
                "compile_args": d.compile_args,
                "link_args": d.link_args,
            }));
        }
    }

    let mut host_compilers = Map::new();
    for (lang, c) in &i.compilers {
        host_compilers.insert(
            (*lang).to_string(),
            json!({
                "id": c.id,
                "version": c.version,
                "full_version": c.full_version,
                "linker_id": c.linker_id,
                "cmd": c.cmd,
            }),
        );
    }
    if let Some(r) = &i.rust {
        host_compilers.insert(
            "rust".into(),
            json!({
                "id": "rustc",
                "version": r.version,
                "target": r.target,
                "cmd": r.cmd,
            }),
        );
    }
    let mut build_compilers = Map::new();
    for (lang, c) in &i.native_compilers {
        build_compilers.insert(
            (*lang).to_string(),
            json!({
                "id": c.id,
                "version": c.version,
                "linker_id": c.linker_id,
                "cmd": c.cmd,
            }),
        );
    }

    let mut subprojects: Vec<String> = i.subprojects.keys().cloned().collect();
    subprojects.sort();
    let mut buildsystem_files: Vec<String> = Vec::new();
    for f in &i.regen {
        let norm = normalize(f);
        if !buildsystem_files.contains(&norm) {
            buildsystem_files.push(norm);
        }
    }

    let data = json!({
        "projectinfo": {
            "descriptive_name": i.project_name,
            "version": i.project_version,
            "subproject_dir": i.subproject_dir,
            "subprojects": subprojects,
        },
        "targets": targets,
        "custom_targets": custom_targets,
        "dependencies": deps,
        "compilers": {
            "host": Json::Object(host_compilers),
            "build": Json::Object(build_compilers),
        },
        "buildsystem_files": buildsystem_files,
    });
    write_if_changed(&join(&i.private, "introspect.json"), &format!("{data:#}\n"))?;
    Ok(())
}

pub fn load_introspect(build: &str) -> Result<Json, String> {
    let p = join(build, "kaon-private/introspect.json");
    if let Ok(text) = read(&p) {
        return json::from_str(&text).map_err(|e| format!("{p}: {e}"));
    }
    if crate::meson_compat::is_meson_build_dir(build) {
        return crate::meson_compat::load_meson_introspect(build);
    }
    if crate::cmake_compat::is_cmake_build_dir(build) {
        return crate::cmake_compat::load_cmake_introspect(build);
    }
    Err(format!("{build} isn't a configured Kaon, Meson, or CMake build folder"))
}

/// Whether someone can mean this target with `wanted`: its first output, its name in the build file, or that with the
/// folder of the build file in front.
pub fn is_named(target: &Json, wanted: &str) -> bool {
    let s = |k: &str| target[k].as_str().unwrap_or_default();
    wanted == s("id") || wanted == s("name") || !s("subdir").is_empty() && wanted == join(s("subdir"), s("name"))
}

/// The first output of the target called `wanted`. Several can have the same name, as a library that is built both ways.
pub fn output_named(build: &str, wanted: &str) -> Result<String, String> {
    let unknown = || format!("unknown target `{wanted}`");
    let meta = load_introspect(build).map_err(|_| unknown())?;
    let mut found: Vec<&str> = ["targets", "custom_targets"]
        .iter()
        .flat_map(|k| meta[*k].as_array().into_iter().flatten())
        .filter(|t| is_named(t, wanted))
        .filter_map(|t| t["id"].as_str())
        .collect();
    found.sort_unstable();
    found.dedup();
    match found[..] {
        [] => Err(unknown()),
        [one] => Ok(one.to_string()),
        _ => Err(format!("`{wanted}` can be several targets: {}", found.join(", "))),
    }
}

fn load_options(build: &str) -> Json {
    let p = join(build, "kaon-private/options.json");
    if let Ok(t) = read(&p)
        && let Ok(j) = json::from_str(&t)
    {
        return j;
    }
    if crate::meson_compat::is_meson_build_dir(build) {
        return crate::meson_compat::load_meson_options(build).unwrap_or(Json::Array(vec![]));
    }
    if crate::cmake_compat::is_cmake_build_dir(build) {
        return crate::cmake_compat::load_cmake_options(build).unwrap_or(Json::Array(vec![]));
    }
    Json::Array(vec![])
}

fn load_tests_json(build: &str) -> Json {
    let p = join(build, "kaon-private/tests.json");
    if let Ok(t) = read(&p)
        && let Ok(j) = json::from_str(&t)
    {
        return j;
    }
    if crate::meson_compat::is_meson_build_dir(build) {
        return crate::meson_compat::load_meson_tests(build).unwrap_or(Json::Null);
    }
    if crate::cmake_compat::is_cmake_build_dir(build) {
        return crate::cmake_compat::load_cmake_tests(build).unwrap_or(Json::Null);
    }
    Json::Null
}

/// `kaon introspect [-C BUILD] [--targets|--buildoptions|--tests|--benchmarks|--projectinfo|--dependencies|--buildsystem-files|--compilers|--all]`
pub fn introspect(args: &[String]) -> Result<u8, String> {
    let mut build = absolute(".");
    let mut wants: Vec<&'static str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else {
            match args[i].as_str() {
                "--targets" => wants.push("targets"),
                "--buildoptions" => wants.push("buildoptions"),
                "--tests" => wants.push("tests"),
                "--benchmarks" => wants.push("benchmarks"),
                "--projectinfo" => wants.push("projectinfo"),
                "--dependencies" => wants.push("dependencies"),
                "--buildsystem-files" => wants.push("buildsystem_files"),
                "--compilers" => wants.push("compilers"),
                "--all" | "-a" => wants.push("all"),
                a if a.starts_with('-') => return Err(format!("introspect: unknown option {a}")),
                a => build = absolute(a),
            }
        }
        i += 1;
    }
    if wants.is_empty() {
        wants.push("all");
    }

    let meta = load_introspect(&build)?;
    let load_opt = || -> Result<Json, String> {
        let p = join(&build, "kaon-private/options.json");
        if let Ok(text) = read(&p) {
            return json::from_str(&text);
        }
        if crate::meson_compat::is_meson_build_dir(&build) {
            return crate::meson_compat::load_meson_options(&build);
        }
        if crate::cmake_compat::is_cmake_build_dir(&build) {
            return crate::cmake_compat::load_cmake_options(&build);
        }
        json::from_str(&read(&p)?)
    };
    let load_tests = |bench: bool| -> Result<Json, String> {
        let p = join(&build, "kaon-private/tests.json");
        let j: Json = if let Ok(text) = read(&p) {
            json::from_str(&text)?
        } else if crate::meson_compat::is_meson_build_dir(&build) {
            crate::meson_compat::load_meson_tests(&build)?
        } else if crate::cmake_compat::is_cmake_build_dir(&build) {
            crate::cmake_compat::load_cmake_tests(&build)?
        } else {
            json::from_str(&read(&p)?)?
        };
        let filtered: Vec<Json> = j["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| (t["is_benchmark"] == true) == bench)
            .cloned()
            .collect();
        Ok(Json::Array(filtered))
    };

    let fetch = |key: &str| -> Result<Json, String> {
        match key {
            "targets" => {
                let mut all = meta["targets"].as_array().cloned().unwrap_or_default();
                all.extend(meta["custom_targets"].as_array().cloned().unwrap_or_default());
                Ok(Json::Array(all))
            }
            "buildoptions" => load_opt(),
            "tests" => load_tests(false),
            "benchmarks" => load_tests(true),
            "projectinfo" => Ok(meta["projectinfo"].clone()),
            "dependencies" => Ok(meta["dependencies"].clone()),
            "buildsystem_files" => Ok(meta["buildsystem_files"].clone()),
            "compilers" => Ok(meta["compilers"].clone()),
            _ => unreachable!(),
        }
    };

    if wants.len() == 1 && wants[0] != "all" {
        let v = fetch(wants[0])?;
        println!("{v:#}");
        return Ok(0);
    }

    let keys: Vec<&str> = if wants.contains(&"all") {
        vec!["projectinfo", "targets", "buildoptions", "tests", "benchmarks", "dependencies", "compilers", "buildsystem_files"]
    } else {
        wants
    };
    let mut out = Map::new();
    for k in keys {
        out.insert(k.to_string(), fetch(k)?);
    }
    println!("{:#}", Json::Object(out));
    Ok(0)
}

/// Builds adjacency map `node_id -> Vec<dep_id>` and display labels from `introspect.json`.
fn build_dag(meta: &Json) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, (String, String, bool)>) {
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut info: BTreeMap<String, (String, String, bool)> = BTreeMap::new();
    let mut valid: HashSet<String> = HashSet::new();

    for t in meta["targets"].as_array().into_iter().flatten() {
        let id = t["id"].as_str().unwrap_or_default().to_string();
        let name = t["name"].as_str().unwrap_or_default().to_string();
        let kind = t["type"].as_str().unwrap_or_default().to_string();
        let def = t["build_by_default"] == true;
        valid.insert(id.clone());
        info.insert(id.clone(), (name, kind, def));
        adj.entry(id).or_default();
    }
    for c in meta["custom_targets"].as_array().into_iter().flatten() {
        let id = c["id"].as_str().unwrap_or_default().to_string();
        let name = c["name"].as_str().unwrap_or_default().to_string();
        let kind = c["type"].as_str().unwrap_or_default().to_string();
        let def = c["build_by_default"] == true;
        valid.insert(id.clone());
        info.insert(id.clone(), (name, kind, def));
        adj.entry(id).or_default();
    }

    for t in meta["targets"].as_array().into_iter().flatten() {
        let id = t["id"].as_str().unwrap_or_default().to_string();
        let mut deps = Vec::new();
        for key in ["link_with", "link_whole", "extracted_from", "generated_from"] {
            for d in t[key].as_array().into_iter().flatten() {
                if let Some(s) = d.as_str()
                    && valid.contains(s)
                    && s != id
                    && !deps.contains(&s.to_string())
                {
                    deps.push(s.to_string());
                }
            }
        }
        adj.insert(id, deps);
    }
    for c in meta["custom_targets"].as_array().into_iter().flatten() {
        let id = c["id"].as_str().unwrap_or_default().to_string();
        let mut deps = Vec::new();
        for d in c["depends_on"].as_array().into_iter().flatten() {
            if let Some(s) = d.as_str()
                && valid.contains(s)
                && s != id
                && !deps.contains(&s.to_string())
            {
                deps.push(s.to_string());
            }
        }
        adj.insert(id, deps);
    }
    (adj, info)
}

/// `kaon graph [-C BUILD] [--format dot|mermaid|json] [--target NAME]`
pub fn graph(args: &[String]) -> Result<u8, String> {
    let mut build = absolute(".");
    let mut format = "dot".to_string();
    let mut focus: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if let Some(v) = value_of(args, &mut i, "--format")? {
            format = v;
        } else if let Some(v) = value_of(args, &mut i, "--target")? {
            focus = Some(v);
        } else if args[i].starts_with('-') {
            return Err(format!("graph: unknown option {}", args[i]));
        } else {
            build = absolute(&args[i]);
        }
        i += 1;
    }

    let meta = load_introspect(&build)?;
    let (adj, info) = build_dag(&meta);

    let keep: BTreeSet<String> = if let Some(target_name) = &focus {
        let mut roots: Vec<String> = info
            .iter()
            .filter(|(id, (name, _, _))| name == target_name || *id == target_name)
            .map(|(id, _)| id.clone())
            .collect();
        if roots.is_empty() {
            return Err(format!("graph: unknown target `{target_name}`"));
        }
        let mut visited = BTreeSet::new();
        while let Some(n) = roots.pop() {
            if visited.insert(n.clone())
                && let Some(deps) = adj.get(&n)
            {
                roots.extend(deps.iter().cloned());
            }
        }
        visited
    } else {
        adj.keys().cloned().collect()
    };

    match format.as_str() {
        "dot" => {
            let mut out = String::from("digraph kaon {\n  rankdir=LR;\n  node [shape=box, fontname=\"sans-serif\"];\n");
            let id_map: HashMap<&String, usize> = keep.iter().enumerate().map(|(idx, k)| (k, idx)).collect();
            for k in &keep {
                let (name, kind, _) = &info[k];
                let shape = match kind.as_str() {
                    "executable" => "doubleoctagon",
                    "custom" | "run" => "ellipse",
                    _ => "box",
                };
                writeln!(out, "  n{} [label=\"{}\\n({})\", shape={shape}];", id_map[k], name.replace('"', "\\\""), kind)
                    .unwrap();
            }
            for k in &keep {
                for d in &adj[k] {
                    if let Some(&to) = id_map.get(d) {
                        writeln!(out, "  n{} -> n{to};", id_map[k]).unwrap();
                    }
                }
            }
            out.push_str("}\n");
            print!("{out}");
        }
        "mermaid" => {
            let mut out = String::from("flowchart LR\n");
            let id_map: HashMap<&String, usize> = keep.iter().enumerate().map(|(idx, k)| (k, idx)).collect();
            for k in &keep {
                let (name, kind, _) = &info[k];
                writeln!(out, "  n{}[\"{} ({})\"]", id_map[k], name.replace('"', "'"), kind).unwrap();
            }
            for k in &keep {
                for d in &adj[k] {
                    if let Some(&to) = id_map.get(d) {
                        writeln!(out, "  n{} --> n{to}", id_map[k]).unwrap();
                    }
                }
            }
            print!("{out}");
        }
        "json" => {
            let nodes: Vec<Json> = keep
                .iter()
                .map(|k| {
                    let (name, kind, def) = &info[k];
                    json!({"id": k, "name": name, "type": kind, "build_by_default": def})
                })
                .collect();
            let mut edges = Vec::new();
            for k in &keep {
                for d in &adj[k] {
                    if keep.contains(d) {
                        edges.push(json!({"from": k, "to": d}));
                    }
                }
            }
            println!("{:#}", json!({"nodes": nodes, "edges": edges}));
        }
        other => return Err(format!("graph: unknown format `{other}`, expected dot, mermaid, or json")),
    }
    Ok(0)
}

/// Computes the longest dependency chain in the DAG (memoized DFS, cycle-safe).
fn critical_path(adj: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    fn dfs(
        node: &str,
        adj: &BTreeMap<String, Vec<String>>,
        memo: &mut HashMap<String, Vec<String>>,
        visiting: &mut HashSet<String>,
    ) -> Vec<String> {
        if let Some(p) = memo.get(node) {
            return p.clone();
        }
        if !visiting.insert(node.to_string()) {
            return vec![node.to_string()];
        }
        let mut best: Vec<String> = Vec::new();
        if let Some(deps) = adj.get(node) {
            for d in deps {
                let cand = dfs(d, adj, memo, visiting);
                if cand.len() > best.len() {
                    best = cand;
                }
            }
        }
        visiting.remove(node);
        best.push(node.to_string());
        memo.insert(node.to_string(), best.clone());
        best
    }
    let mut memo = HashMap::new();
    let mut visiting = HashSet::new();
    let mut best = Vec::new();
    for node in adj.keys() {
        let cand = dfs(node, adj, &mut memo, &mut visiting);
        if cand.len() > best.len() {
            best = cand;
        }
    }
    best
}

/// `kaon analyze [-C BUILD] [--json]`
pub fn analyze(args: &[String]) -> Result<u8, String> {
    let mut build = absolute(".");
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if args[i] == "--json" {
            as_json = true;
        } else if args[i].starts_with('-') {
            return Err(format!("analyze: unknown option {}", args[i]));
        } else {
            build = absolute(&args[i]);
        }
        i += 1;
    }

    let meta = load_introspect(&build)?;
    let (adj, info) = build_dag(&meta);
    let crit = critical_path(&adj);

    let targets = meta["targets"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let custom = meta["custom_targets"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let total_objects: u64 = targets.iter().filter_map(|t| t["object_count"].as_u64()).sum();
    let total_unity_src: u64 = targets.iter().filter_map(|t| t["unity_eligible"].as_u64()).sum();
    let unity_units_est: u64 = targets
        .iter()
        .filter_map(|t| t["unity_eligible"].as_u64())
        .map(|n| if n <= 1 { n } else { n.div_ceil(4) })
        .sum();
    let unity_saved = total_unity_src.saturating_sub(unity_units_est);

    // Header fan-out bottlenecks: targets with generated headers serializing >= 4 objects.
    let mut header_bottlenecks: Vec<(String, u64, u64)> = targets
        .iter()
        .filter_map(|t| {
            let h = t["header_dep_count"].as_u64().unwrap_or(0);
            let o = t["object_count"].as_u64().unwrap_or(0);
            (h > 0 && o >= 4).then(|| (t["name"].as_str().unwrap_or_default().to_string(), h, o))
        })
        .collect();
    header_bottlenecks.sort_by(|a, b| (b.2 * b.1).cmp(&(a.2 * a.1)));

    // Heaviest targets by object count.
    let mut heaviest: Vec<(String, u64, u64)> = targets
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap_or_default().to_string(),
                t["object_count"].as_u64().unwrap_or(0),
                t["include_dir_count"].as_u64().unwrap_or(0),
            )
        })
        .filter(|(_, o, _)| *o > 0)
        .collect();
    heaviest.sort_by(|a, b| b.1.cmp(&a.1));
    heaviest.truncate(5);

    // Reachable from default targets.
    let mut reachable = HashSet::new();
    let mut stack: Vec<String> = info.iter().filter(|(_, (_, _, def))| *def).map(|(id, _)| id.clone()).collect();
    while let Some(n) = stack.pop() {
        if reachable.insert(n.clone())
            && let Some(deps) = adj.get(&n)
        {
            stack.extend(deps.iter().cloned());
        }
    }
    let mut unreferenced: Vec<String> = info
        .iter()
        .filter(|(id, (_, kind, def))| !*def && kind != "run" && !reachable.contains(*id))
        .map(|(_, (name, _, _))| name.clone())
        .collect();
    unreferenced.sort();

    if as_json {
        let report = json!({
            "project": meta["projectinfo"]["descriptive_name"].clone(),
            "build_targets": targets.len(),
            "custom_targets": custom.len(),
            "total_objects": total_objects,
            "critical_path_depth": crit.len(),
            "critical_path": crit,
            "header_bottlenecks": header_bottlenecks.iter().map(|(n, h, o)| json!({"target": n, "headers": h, "blocked_objects": o})).collect::<Vec<_>>(),
            "unity_estimate": {
                "eligible_sources": total_unity_src,
                "estimated_units_at_size_4": unity_units_est,
                "compile_steps_saved": unity_saved,
            },
            "heaviest_targets": heaviest.iter().map(|(n, o, inc)| json!({"target": n, "objects": o, "include_dirs": inc})).collect::<Vec<_>>(),
            "unreferenced_targets": unreferenced,
        });
        println!("{report:#}");
        return Ok(0);
    }

    let project = meta["projectinfo"]["descriptive_name"].as_str().unwrap_or("project");
    println!("{} — Build Graph Analysis", paint(project, 1));
    println!(
        "  Targets: {} build, {} custom  |  Compile units: {total_objects}",
        targets.len(),
        custom.len()
    );
    if !crit.is_empty() {
        let chain: Vec<String> = crit
            .iter()
            .map(|id| info.get(id).map_or_else(|| id.clone(), |(n, _, _)| n.clone()))
            .collect();
        println!("\n{} (depth {}):", paint("Critical path", 1), crit.len());
        println!("  {}", chain.join(" -> "));
    }
    if !header_bottlenecks.is_empty() {
        println!("\n{}:", paint("Generated-header fan-out bottlenecks", 33));
        for (name, h, o) in header_bottlenecks.iter().take(5) {
            println!("  {name}: {h} generated header(s) serialize {o} compile unit(s)");
        }
    }
    if unity_saved > 0 {
        let pct = (unity_saved as f64 / total_unity_src.max(1) as f64) * 100.0;
        println!(
            "\n{}: enabling `-Dunity=smart` (PGBO git-aware) or `-Dunity=on` would cut C/C++ compile steps from {total_unity_src} to {unity_units_est} (-{unity_saved}, -{pct:.0}%).",
            paint("Unity build opportunity", 32)
        );
    }
    if !heaviest.is_empty() {
        println!("\n{}:", paint("Heaviest targets", 1));
        for (name, o, inc) in &heaviest {
            println!("  {name:<32} {o:>5} objects   {inc:>3} include dirs");
        }
    }
    // Closed-loop PGBO telemetry from `.kaon_log` and `.kaon_deps`
    let build_log = crate::exec::load_build_log(&build);
    if !build_log.is_empty() {
        let mut slowest: Vec<(&String, u64)> = build_log.iter().map(|(k, v)| (k, v.duration_ms())).collect();
        slowest.sort_by(|a, b| b.1.cmp(&a.1));
        let total_cpu_ms: u64 = slowest.iter().map(|(_, ms)| *ms).sum();
        println!(
            "\n{} ({} logged outputs, {:.2}s aggregate CPU time):",
            paint("Profile-guided build telemetry", 36),
            slowest.len(),
            total_cpu_ms as f64 / 1000.0
        );
        for (out, ms) in slowest.iter().take(5) {
            println!("  {:>6} ms  {out}", ms);
        }
    }
    let deps_db = crate::exec::load_deps_db(&build);
    if !deps_db.is_empty() {
        let mut hdr_cost: HashMap<String, (usize, u64)> = HashMap::new();
        for (obj, entry) in &deps_db {
            let tu_ms = build_log.get(obj).map_or(50, |l| l.duration_ms().max(1));
            for h in &entry.deps {
                if matches!(ext(h), "h" | "hpp" | "hh" | "hxx" | "inl") {
                    let e = hdr_cost.entry(h.clone()).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += tu_ms;
                }
            }
        }
        let mut ranked: Vec<(String, usize, u64)> = hdr_cost.into_iter().map(|(h, (c, ms))| (h, c, ms)).collect();
        ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        if !ranked.is_empty() {
            println!("\n{} (top PCH candidates):", paint("Header parse-cost hotspots", 33));
            for (h, cnt, ms) in ranked.iter().take(5) {
                println!("  {cnt:>4} TUs   {:>6.2}s aggregate   {}", *ms as f64 / 1000.0, basename(h));
            }
        }
    }
    if !unreferenced.is_empty() {
        println!("\n{} ({}): {}", paint("Non-default targets", 1), unreferenced.len(), unreferenced.join(", "));
    }
    Ok(0)
}

fn critical_path_depth(meta: &Json) -> usize {
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    let mut nodes: Vec<String> = Vec::new();
    for t in meta["targets"].as_array().into_iter().flatten() {
        let id = t["id"].as_str().unwrap_or_default().to_string();
        let mut deps: Vec<String> = ["link_with", "link_whole", "extracted_from", "generated_from"]
            .into_iter()
            .flat_map(|key| t[key].as_array().into_iter().flatten())
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        deps.sort();
        deps.dedup();
        adj.insert(id.clone(), deps);
        nodes.push(id);
    }
    for c in meta["custom_targets"].as_array().into_iter().flatten() {
        let id = c["id"].as_str().unwrap_or_default().to_string();
        let mut deps: Vec<String> =
            c["depends_on"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
        deps.sort();
        deps.dedup();
        adj.insert(id.clone(), deps);
        nodes.push(id);
    }
    let mut memo: HashMap<String, usize> = HashMap::new();
    fn depth(n: &str, adj: &HashMap<String, Vec<String>>, memo: &mut HashMap<String, usize>, visiting: &mut HashSet<String>) -> usize {
        if let Some(&d) = memo.get(n) {
            return d;
        }
        if !visiting.insert(n.to_string()) {
            return 0;
        }
        let best = adj.get(n).into_iter().flatten().map(|d| depth(d, adj, memo, visiting)).max().unwrap_or(0);
        visiting.remove(n);
        memo.insert(n.to_string(), 1 + best);
        1 + best
    }
    let mut visiting = HashSet::new();
    nodes.iter().map(|n| depth(n, &adj, &mut memo, &mut visiting)).max().unwrap_or(0)
}

/// `kaon diff BUILD_A BUILD_B [--json]`
pub fn diff(args: &[String]) -> Result<u8, String> {
    let mut dirs: Vec<String> = Vec::new();
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            s if s.starts_with('-') => return Err(format!("diff: unknown option {s}")),
            s => dirs.push(absolute(s)),
        }
    }
    if dirs.len() != 2 {
        return Err("usage: kaon diff BUILD_A BUILD_B [--json]".into());
    }
    let a = load_introspect(&dirs[0])?;
    let b = load_introspect(&dirs[1])?;

    // 1. Options diff (stored in kaon-private/options.json)
    let opt_map = |dir: &str| -> BTreeMap<String, String> {
        load_options(dir)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| Some((o["name"].as_str()?.to_string(), o["value"].to_string())))
            .collect()
    };
    let (oa, ob) = (opt_map(&dirs[0]), opt_map(&dirs[1]));
    let mut opt_changes: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let all_opts: BTreeSet<&String> = oa.keys().chain(ob.keys()).collect();
    for k in all_opts {
        let (va, vb) = (oa.get(k), ob.get(k));
        if va != vb {
            opt_changes.push((k.clone(), va.cloned(), vb.cloned()));
        }
    }

    // 2. Compilers diff
    let comp_map = |m: &Json| -> BTreeMap<String, String> {
        m["compilers"]["host"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| {
                let exe = v["cmd"].as_array().and_then(|arr| arr.first()).and_then(|x| x.as_str()).unwrap_or("");
                let ver = v["version"].as_str().unwrap_or("");
                (k.clone(), format!("{exe} {ver}").trim().to_string())
            })
            .collect()
    };
    let (ca, cb) = (comp_map(&a), comp_map(&b));
    let mut comp_changes: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for k in ca.keys().chain(cb.keys()).collect::<BTreeSet<_>>() {
        if ca.get(k) != cb.get(k) {
            comp_changes.push((k.clone(), ca.get(k).cloned(), cb.get(k).cloned()));
        }
    }

    // 3. Targets diff
    struct TgtSnap {
        kind: String,
        sources: BTreeSet<String>,
        depends: BTreeSet<String>,
        objects: u64,
    }
    let tgt_map = |m: &Json| -> BTreeMap<String, TgtSnap> {
        m["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                let name = t["name"].as_str().unwrap_or_default().to_string();
                let kind = t["type"].as_str().unwrap_or_default().to_string();
                let sources = t["sources"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
                let depends = ["link_with", "link_whole", "extracted_from", "generated_from"]
                    .into_iter()
                    .flat_map(|key| t[key].as_array().into_iter().flatten())
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
                let objects = t["object_count"].as_u64().unwrap_or(0);
                (name, TgtSnap { kind, sources, depends, objects })
            })
            .collect()
    };
    let (ta, tb) = (tgt_map(&a), tgt_map(&b));
    let mut tgt_added: Vec<String> = Vec::new();
    let mut tgt_removed: Vec<String> = Vec::new();
    let mut tgt_changed: Vec<(String, Vec<String>)> = Vec::new();
    for name in ta.keys().chain(tb.keys()).collect::<BTreeSet<_>>() {
        match (ta.get(name), tb.get(name)) {
            (None, Some(_)) => tgt_added.push(name.clone()),
            (Some(_), None) => tgt_removed.push(name.clone()),
            (Some(sa), Some(sb)) => {
                let mut notes = Vec::new();
                if sa.kind != sb.kind {
                    notes.push(format!("type: {} -> {}", sa.kind, sb.kind));
                }
                if sa.objects != sb.objects {
                    notes.push(format!("objects: {} -> {}", sa.objects, sb.objects));
                }
                let src_add: Vec<&String> = sb.sources.difference(&sa.sources).collect();
                let src_rem: Vec<&String> = sa.sources.difference(&sb.sources).collect();
                if !src_add.is_empty() {
                    notes.push(format!("+{} source(s)", src_add.len()));
                }
                if !src_rem.is_empty() {
                    notes.push(format!("-{} source(s)", src_rem.len()));
                }
                if sa.depends != sb.depends {
                    notes.push(format!("deps: {} -> {}", sa.depends.len(), sb.depends.len()));
                }
                if !notes.is_empty() {
                    tgt_changed.push((name.clone(), notes));
                }
            }
            (None, None) => {}
        }
    }

    // 4. Tests & Benchmarks diff (stored in kaon-private/tests.json)
    let test_set = |dir: &str, bench: bool| -> BTreeSet<String> {
        load_tests_json(dir)["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| (t["is_benchmark"] == true) == bench)
            .filter_map(|t| t["name"].as_str().map(String::from))
            .collect()
    };
    let (tsa, tsb) = (test_set(&dirs[0], false), test_set(&dirs[1], false));
    let tests_added: Vec<String> = tsb.difference(&tsa).cloned().collect();
    let tests_removed: Vec<String> = tsa.difference(&tsb).cloned().collect();
    let (bsa, bsb) = (test_set(&dirs[0], true), test_set(&dirs[1], true));
    let benches_added: Vec<String> = bsb.difference(&bsa).cloned().collect();
    let benches_removed: Vec<String> = bsa.difference(&bsb).cloned().collect();

    let (crit_a, crit_b) = (critical_path_depth(&a), critical_path_depth(&b));
    let has_diff = !opt_changes.is_empty()
        || !comp_changes.is_empty()
        || !tgt_added.is_empty()
        || !tgt_removed.is_empty()
        || !tgt_changed.is_empty()
        || !tests_added.is_empty()
        || !tests_removed.is_empty()
        || !benches_added.is_empty()
        || !benches_removed.is_empty()
        || crit_a != crit_b;

    if as_json {
        let out = json!({
            "build_a": dirs[0],
            "build_b": dirs[1],
            "identical": !has_diff,
            "critical_path_depth": {"a": crit_a, "b": crit_b, "delta": crit_b as i64 - crit_a as i64},
            "options": opt_changes.iter().map(|(k, va, vb)| json!({"name": k, "a": va, "b": vb})).collect::<Vec<_>>(),
            "compilers": comp_changes.iter().map(|(k, va, vb)| json!({"lang": k, "a": va, "b": vb})).collect::<Vec<_>>(),
            "targets": {
                "added": tgt_added,
                "removed": tgt_removed,
                "changed": tgt_changed.iter().map(|(n, notes)| json!({"name": n, "changes": notes})).collect::<Vec<_>>(),
            },
            "tests": {"added": tests_added, "removed": tests_removed},
            "benchmarks": {"added": benches_added, "removed": benches_removed},
        });
        println!("{out:#}");
        return Ok(0);
    }

    if !has_diff {
        println!("Builds are structurally identical.");
        return Ok(0);
    }
    println!("{} {} -> {}", paint("Diff:", 1), dirs[0], dirs[1]);
    if crit_a != crit_b {
        println!("  Critical path depth: {crit_a} -> {crit_b} ({:+})", crit_b as i64 - crit_a as i64);
    }
    if !opt_changes.is_empty() {
        println!("\n{}:", paint("Options", 1));
        for (k, va, vb) in &opt_changes {
            match (va, vb) {
                (Some(x), Some(y)) => println!("  {} {k}: {x} -> {y}", paint("~", 33)),
                (None, Some(y)) => println!("  {} {k}: {y}", paint("+", 32)),
                (Some(x), None) => println!("  {} {k}: {x}", paint("-", 31)),
                (None, None) => {}
            }
        }
    }
    if !comp_changes.is_empty() {
        println!("\n{}:", paint("Compilers", 1));
        for (k, va, vb) in &comp_changes {
            println!("  {} {k}: {} -> {}", paint("~", 33), va.as_deref().unwrap_or("<none>"), vb.as_deref().unwrap_or("<none>"));
        }
    }
    if !tgt_added.is_empty() || !tgt_removed.is_empty() || !tgt_changed.is_empty() {
        println!("\n{}:", paint("Targets", 1));
        for n in &tgt_added {
            println!("  {} {n}", paint("+", 32));
        }
        for n in &tgt_removed {
            println!("  {} {n}", paint("-", 31));
        }
        for (n, notes) in &tgt_changed {
            println!("  {} {n} ({})", paint("~", 33), notes.join(", "));
        }
    }
    if !tests_added.is_empty() || !tests_removed.is_empty() {
        println!("\n{}:", paint("Tests", 1));
        for n in &tests_added {
            println!("  {} {n}", paint("+", 32));
        }
        for n in &tests_removed {
            println!("  {} {n}", paint("-", 31));
        }
    }
    if !benches_added.is_empty() || !benches_removed.is_empty() {
        println!("\n{}:", paint("Benchmarks", 1));
        for n in &benches_added {
            println!("  {} {n}", paint("+", 32));
        }
        for n in &benches_removed {
            println!("  {} {n}", paint("-", 31));
        }
    }
    Ok(0)
}

/// `kaon doctor [-C BUILD_FOLDER | BUILD_FOLDER] [--strict] [--hygiene] [--repro] [--json]`
pub fn doctor(args: &[String]) -> Result<u8, String> {
    let mut build = String::new();
    let mut strict = false;
    let mut hygiene = false;
    let mut repro = false;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else {
            match args[i].as_str() {
                "--strict" => strict = true,
                "--hygiene" => hygiene = true,
                "--repro" => repro = true,
                "--json" => as_json = true,
                a if a.starts_with('-') => return Err(format!("doctor: unknown option {a}")),
                a if build.is_empty() => build = absolute(a),
                a => return Err(format!("doctor: unexpected argument {a}")),
            }
        }
        i += 1;
    }
    if build.is_empty() {
        build = absolute(".");
    }
    let meta = load_introspect(&build)?;
    let mut findings: Vec<(&'static str, String, String)> = Vec::new(); // (severity, category, message)

    // 1. Check buildsystem_files exist
    for f in meta["buildsystem_files"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
        if !std::path::Path::new(f).exists() {
            findings.push(("error", "files".into(), format!("missing buildsystem file: {f}")));
        }
    }

    // 2. Check target sources: missing files, duplicates within target, and cross-target shared sources
    let mut source_owners: HashMap<String, Vec<String>> = HashMap::new();
    for t in meta["targets"].as_array().into_iter().flatten() {
        let tname = t["name"].as_str().unwrap_or_default().to_string();
        let mut seen = HashSet::new();
        for s in t["sources"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
            if !seen.insert(s) {
                findings.push(("error", "sources".into(), format!("target `{tname}` lists duplicate source: {s}")));
            }
            // Only check non-generated source paths (outside build dir)
            if !s.starts_with(&build) && !std::path::Path::new(s).exists() {
                findings.push(("error", "sources".into(), format!("target `{tname}` references missing source: {s}")));
            }
            source_owners.entry(s.to_string()).or_default().push(tname.clone());
        }
    }
    let mut shared_srcs: Vec<(String, Vec<String>)> = source_owners
        .into_iter()
        .filter(|(_, owners)| {
            let uniq: HashSet<&String> = owners.iter().collect();
            uniq.len() > 1
        })
        .collect();
    shared_srcs.sort_by(|a, b| a.0.cmp(&b.0));
    for (src, mut owners) in shared_srcs {
        owners.sort();
        owners.dedup();
        findings.push((
            "info",
            "sources".into(),
            format!("source `{}` is compiled by {} targets ({})", basename(&src), owners.len(), owners.join(", ")),
        ));
    }

    // 3. Option hygiene (from kaon-private/options.json)
    let opts_json = load_options(&build);
    let mut opts: HashMap<String, &Json> = HashMap::new();
    for o in opts_json.as_array().into_iter().flatten() {
        if let Some(n) = o["name"].as_str() {
            opts.insert(n.to_string(), &o["value"]);
        }
    }
    let is_one = |v: &Json| v.as_i64() == Some(1) || v.as_str() == Some("1");
    let is_true = |v: &Json| v.as_bool() == Some(true) || v.as_str() == Some("true");
    if opts.get("unity").and_then(|v| v.as_str()) == Some("on")
        && opts.get("unity_size").is_some_and(|v| is_one(v))
    {
        findings.push(("warn", "options".into(), "unity=on with unity_size=1 provides no batching benefit".into()));
    }
    if opts.get("buildtype").and_then(|v| v.as_str()) == Some("debug")
        && opts.get("b_lto").is_some_and(|v| is_true(v))
    {
        findings.push(("warn", "options".into(), "b_lto=true is enabled in a debug build, which slows down incremental links".into()));
    }

    // 4. Toolchain health
    for (lang, c) in meta["compilers"]["host"].as_object().into_iter().flatten() {
        if let Some(exe) = c["cmd"].as_array().and_then(|a| a.first()).and_then(|v| v.as_str())
            && which(exe).is_none()
            && !std::path::Path::new(exe).exists()
        {
            findings.push(("error", "toolchain".into(), format!("{lang} compiler `{exe}` is not found on PATH")));
        }
    }

    // 5. Test hygiene: duplicate test names (from kaon-private/tests.json)
    let tests_json = load_tests_json(&build);
    let mut seen_tests = HashSet::new();
    for t in tests_json["tests"].as_array().into_iter().flatten() {
        if let Some(n) = t["name"].as_str()
            && !seen_tests.insert(n.to_string())
        {
            findings.push(("warn", "tests".into(), format!("duplicate test name `{n}`")));
        }
    }

    // 6. Depfile header hygiene (`--hygiene`)
    if hygiene {
        let deps_db = crate::exec::load_deps_db(&build);
        if deps_db.is_empty() {
            findings.push(("info", "hygiene".into(), "no .kaon_deps database yet — run `kaon compile` once to enable header fan-in analysis".into()));
        } else {
            let mut fan_in: HashMap<String, usize> = HashMap::new();
            for entry in deps_db.values() {
                for h in &entry.deps {
                    if matches!(ext(h), "h" | "hpp" | "hh" | "hxx") {
                        *fan_in.entry(h.clone()).or_insert(0) += 1;
                    }
                }
            }
            let mut heavy: Vec<(String, usize)> = fan_in.into_iter().filter(|(_, c)| *c >= 15).collect();
            heavy.sort_by(|a, b| b.1.cmp(&a.1));
            for (h, c) in heavy.into_iter().take(5) {
                findings.push(("info", "hygiene".into(), format!("header `{}` is included by {c} TUs (strong PCH or forward-declaration candidate)", basename(&h))));
            }
        }
    }

    // 7. Reproducibility audit (`--repro`)
    if repro {
        if let Ok(cc_text) = read(&join(&build, "compile_commands.json")) {
            if !cc_text.contains("-ffile-prefix-map=") && !cc_text.contains("-fdebug-prefix-map=") {
                findings.push(("warn", "repro".into(), "compile flags lack `-ffile-prefix-map=` / `-fdebug-prefix-map=`; absolute paths may leak into binaries and reduce CAS hit rates".into()));
            }
            if cc_text.contains("__DATE__") || cc_text.contains("__TIME__") {
                findings.push(("warn", "repro".into(), "build flags reference __DATE__ or __TIME__, breaking deterministic caching".into()));
            }
        }
    }

    let errors = findings.iter().filter(|(s, _, _)| *s == "error").count();
    let warns = findings.iter().filter(|(s, _, _)| *s == "warn").count();
    let infos = findings.iter().filter(|(s, _, _)| *s == "info").count();
    let exit_code = u8::from(errors > 0 || (strict && warns > 0));

    if as_json {
        let out = json!({
            "build_dir": build,
            "errors": errors,
            "warnings": warns,
            "info": infos,
            "healthy": exit_code == 0,
            "findings": findings.iter().map(|(s, c, m)| json!({"severity": s, "category": c, "message": m})).collect::<Vec<_>>(),
        });
        println!("{out:#}");
        return Ok(exit_code);
    }

    let project = meta["projectinfo"]["descriptive_name"].as_str().unwrap_or("project");
    println!("{} — Build Doctor", paint(project, 1));
    if findings.is_empty() {
        println!("  {} No issues found.", paint("OK", 32));
        return Ok(0);
    }
    for (sev, cat, msg) in &findings {
        let tag = match *sev {
            "error" => paint("ERROR", 31),
            "warn" => paint("WARN ", 33),
            _ => paint("INFO ", 36),
        };
        println!("  [{tag}] ({cat}) {msg}");
    }
    println!("\nSummary: {errors} error(s), {warns} warning(s), {infos} info");
    Ok(exit_code)
}

/// `kaon clean [-C BUILD_FOLDER | BUILD_FOLDER] [--dry-run]`
pub fn clean(args: &[String]) -> Result<u8, String> {
    let mut build = String::new();
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else {
            match args[i].as_str() {
                "--dry-run" | "-n" => dry_run = true,
                a if a.starts_with('-') => return Err(format!("clean: unknown option {a}")),
                a if build.is_empty() => build = absolute(a),
                a => return Err(format!("clean: unexpected argument {a}")),
            }
        }
        i += 1;
    }
    if build.is_empty() {
        build = absolute(".");
    }
    let meta = load_introspect(&build)?;
    let mut removed_files = 0usize;
    let mut removed_dirs = 0usize;
    let mut remove_path = |p: &str| -> Result<(), String> {
        let path = std::path::Path::new(p);
        if !path.exists() {
            return Ok(());
        }
        if path.is_dir() {
            if dry_run {
                println!("would remove dir:  {p}");
            } else {
                std::fs::remove_dir_all(path).map_err(|e| format!("can't remove {p}: {e}"))?;
            }
            removed_dirs += 1;
        } else {
            if dry_run {
                println!("would remove file: {p}");
            } else {
                std::fs::remove_file(path).map_err(|e| format!("can't remove {p}: {e}"))?;
            }
            removed_files += 1;
        }
        Ok(())
    };

    for t in meta["targets"].as_array().into_iter().flatten() {
        for f in t["filename"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
            remove_path(f)?;
            remove_path(&format!("{f}.p"))?;
            remove_path(&format!("{f}.rsp"))?;
        }
    }
    for c in meta["custom_targets"].as_array().into_iter().flatten() {
        if c["run_only"] == true {
            continue;
        }
        for f in c["outputs"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
            let full = if is_abs(f) { f.to_string() } else { join(&build, f) };
            remove_path(&full)?;
        }
    }
    let verb = if dry_run { "Would remove" } else { "Cleaned" };
    println!("{verb} {removed_files} file(s) and {removed_dirs} object folder(s) in {build}");
    Ok(0)
}
