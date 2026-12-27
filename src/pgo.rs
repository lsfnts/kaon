//! Profile-guided optimization (`b_pgo=off|generate|use|auto`) for Clang and Rust.

use crate::json;
use crate::json::Value as Json;
use crate::util::*;
use std::path::Path;
use std::process::Command;

pub fn target_slug(b_target: &str, system: &str, cpu_family: &str) -> String {
    if !b_target.is_empty() {
        b_target.to_string()
    } else {
        format!("{system}-{cpu_family}")
    }
}

pub fn pgo_dir(build: &str, b_target: &str, system: &str, cpu_family: &str, override_dir: &str) -> String {
    if !override_dir.is_empty() {
        normalize(&absolute(override_dir))
    } else {
        let parent = dirname(build);
        let name = format!("kaon-pgo-{}", target_slug(b_target, system, cpu_family));
        normalize(&join(parent, &name))
    }
}

pub fn merged_path(dir: &str) -> String {
    normalize(&join(dir, "merged.profdata"))
}

pub fn find_profdata(compiler_hint: Option<&str>) -> Result<String, String> {
    compiler_hint
        .and_then(|c| crate::xclang::tool_for(c, "llvm-profdata"))
        .or_else(|| crate::xclang::tool("llvm-profdata"))
        .or_else(|| which("llvm-profdata"))
        .ok_or_else(|| "b_pgo needs `llvm-profdata`, which comes with xclang or LLVM".to_string())
}

pub fn raw_profiles(dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "profraw") && p.is_file() {
            out.push(normalize(&slashes(&p.to_string_lossy())));
        }
    }
    out.sort();
    out
}

fn file_mtime(p: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

/// Merges `*.profraw` files in `dir` into `merged.profdata` if there are new ones.
pub fn merge_if_needed(dir: &str, compiler_hint: Option<&str>) -> Result<String, String> {
    let raws = raw_profiles(dir);
    let merged = merged_path(dir);
    if raws.is_empty() {
        if is_file(&merged) {
            return Ok(merged);
        }
        return Err(format!("no PGO profiles (*.profraw) found in {dir}"));
    }
    if let Some(merged_mt) = file_mtime(&merged) {
        let newest_raw = raws.iter().filter_map(|r| file_mtime(r)).max();
        if newest_raw.is_none_or(|rt| rt <= merged_mt) {
            return Ok(merged);
        }
    }
    let tool = find_profdata(compiler_hint)?;
    mkdir(dir)?;
    let tmp = format!("{merged}.tmp.{}", std::process::id());
    let mut cmd = Command::new(&tool);
    cmd.arg("merge").arg(format!("-output={tmp}")).args(&raws);
    let out = cmd.output().map_err(|e| format!("can't run {tool}: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "llvm-profdata merge failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if Path::new(&merged).exists() {
        let _ = std::fs::remove_file(&merged);
    }
    std::fs::rename(&tmp, &merged).map_err(|e| format!("can't write {merged}: {e}"))?;
    println!("Merged {} PGO profile(s) into {merged}", raws.len());
    Ok(merged)
}

pub fn clear_profiles(dir: &str, include_merged: bool) {
    for r in raw_profiles(dir) {
        let _ = std::fs::remove_file(&r);
    }
    if include_merged {
        let _ = std::fs::remove_file(merged_path(dir));
    }
}

/// Runs before `kaon compile`: merges profiles for `b_pgo=use`, or executes the
/// generate -> run -> merge cycle for `b_pgo=auto`.
pub fn before_compile(build: &str, retrain: bool) -> Result<(), String> {
    let meta_path = join(build, "kaon-private/pgo.json");
    if !is_file(&meta_path) {
        return Ok(());
    }
    let meta: Json = json::from_str(&read(&meta_path)?)?;
    let mode = meta["mode"].as_str().unwrap_or("off");
    if mode != "use" && mode != "auto" {
        return Ok(());
    }
    let dir = meta["dir"].as_str().unwrap_or_default().to_string();
    let merged = meta["merged"].as_str().unwrap_or_default().to_string();
    let compiler_hint = meta["compiler"].as_str().filter(|s| !s.is_empty());

    if mode == "use" {
        merge_if_needed(&dir, compiler_hint)?;
        return Ok(());
    }

    // mode == "auto"
    if !retrain && is_file(&merged) {
        if !raw_profiles(&dir).is_empty() {
            merge_if_needed(&dir, compiler_hint)?;
        }
        return Ok(());
    }

    let cross = meta["cross"].as_bool().unwrap_or(false);
    let has_wrapper = meta["has_exe_wrapper"].as_bool().unwrap_or(false);
    if cross && !has_wrapper {
        return Err("b_pgo=auto can't run programs built for another target without an exe_wrapper".into());
    }

    let tests_json: Json = json::from_str(&read(&join(build, "kaon-private/tests.json"))?)?;
    let tests = tests_json["tests"].as_array().cloned().unwrap_or_default();
    if tests.is_empty() {
        return Err("b_pgo=auto needs at least one benchmark or test to collect profiles".into());
    }
    let has_bench = tests.iter().any(|t| t["is_benchmark"].as_bool().unwrap_or(false));

    mkdir(&dir)?;
    clear_profiles(&dir, retrain);

    let state = crate::State::load(build)?;
    // Sibling folder so relative source paths from the build directory match Clang's static function profile names.
    let gen_build = format!("{build}-pgo-gen");
    let mut gen_args = vec!["setup".to_string(), gen_build.clone(), state.src.clone()];
    if let Some(ref prof) = state.profile {
        gen_args.extend(["--profile".into(), prof.clone()]);
    }
    for n in &state.native {
        gen_args.extend(["--native-file".into(), n.clone()]);
    }
    for c in &state.cross {
        gen_args.extend(["--cross-file".into(), c.clone()]);
    }
    for (k, v) in &state.options {
        if k == "b_pgo" || k == "b_pgo_dir" {
            continue;
        }
        gen_args.push(format!("-D{k}={v}"));
    }
    gen_args.push("-Db_pgo=generate".into());
    gen_args.push(format!("-Db_pgo_dir={dir}"));

    let kaon = std::env::current_exe().map_err(|e| e.to_string())?;
    let run = |args: &[String], what: &str| -> Result<(), String> {
        let status = Command::new(&kaon).args(args).status().map_err(|e| format!("can't run kaon {what}: {e}"))?;
        if !status.success() {
            return Err(format!("b_pgo=auto {what} failed"));
        }
        Ok(())
    };
    println!("PGO auto: configuring instrumentation build in {gen_build}");
    run(&gen_args, "setup")?;
    println!("PGO auto: building instrumented targets");
    run(&["compile".into(), "-C".into(), gen_build.clone()], "compile")?;
    let mut test_args = vec!["test".into(), "-C".into(), gen_build, "--no-rebuild".into()];
    if has_bench {
        println!("PGO auto: running benchmarks to collect profiles");
        test_args.push("--benchmark".into());
    } else {
        println!("PGO auto: running tests to collect profiles");
    }
    run(&test_args, "test")?;
    merge_if_needed(&dir, compiler_hint)?;
    Ok(())
}
