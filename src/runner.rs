//! Runs Shuriken, tests, and commands that need an environment or files for their input and output.

use crate::util::*;
use crate::{paint, value_of};
use crate::json;
use crate::json::Value as Json;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

/// Builds with the Shuriken that is part of Kaon.
pub fn shuriken(build: &str, args: &[String]) -> Result<u8, String> {
    if !is_file(&join(build, "build.shuriken")) && !is_file(&join(build, "build.ninja")) {
        return Err(format!("{build} has neither build.shuriken nor build.ninja"));
    }
    crate::exec::run_build(build, args)
}

/// Housekeeping, which the build works without.
pub fn shuriken_quiet(build: &str, args: &[&str]) {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let _ = crate::exec::run_build(build, &owned);
}

/// `kaon exec [--env K=V]... [--capture FILE] [--feed FILE] -- COMMAND...`
pub fn exec(args: &[String]) -> Result<u8, String> {
    let mut c_args = &args[..0];
    let (mut env, mut capture, mut feed) = (Vec::new(), None, None);
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            c_args = &args[i + 1..];
            break;
        }
        if let Some(e) = value_of(args, &mut i, "--env")? {
            env.push(e);
        } else if let Some(f) = value_of(args, &mut i, "--capture")? {
            capture = Some(f);
        } else if let Some(f) = value_of(args, &mut i, "--feed")? {
            feed = Some(f);
        } else {
            return Err(format!("exec: unknown option {}", args[i]));
        }
        i += 1;
    }
    let Some(program) = c_args.first() else { return Err("exec needs a command".into()) };
    let mut c = Command::new(program_path(program));
    c.args(&c_args[1..]).envs(env.iter().filter_map(|e| e.split_once('=')));
    if let Some(f) = &feed {
        c.stdin(std::fs::File::open(f).map_err(|e| format!("can't read {f}: {e}"))?);
    }
    let fail = |e| format!("can't run {program}: {e}");
    let Some(out) = capture else {
        return Ok(u8::try_from(c.status().map_err(fail)?.code().unwrap_or(1)).unwrap_or(1));
    };
    let o = c.stderr(Stdio::inherit()).output().map_err(fail)?;
    if !o.status.success() {
        return Ok(u8::try_from(o.status.code().unwrap_or(1)).unwrap_or(1));
    }
    // An output that didn't change keeps its time stamp, so that nothing after it is built again.
    if !std::fs::read(&out).is_ok_and(|old| old == o.stdout) {
        std::fs::write(&out, &o.stdout).map_err(|e| format!("can't write {out}: {e}"))?;
    }
    Ok(0)
}

struct TestCase {
    name: String,
    suites: Vec<String>,
    cmd: Vec<String>,
    env: Vec<(String, String)>,
    workdir: String,
    timeout: i64,
    should_fail: bool,
    parallel: bool,
    priority: i64,
}

struct TestSetupCfg {
    name: String,
    env: Vec<(String, String)>,
    exe_wrapper: Vec<String>,
    timeout_multiplier: Option<f64>,
    exclude_suites: Vec<String>,
    is_default: bool,
}

#[derive(PartialEq, Clone, Copy)]
enum Outcome {
    Ok,
    Fail,
    Skip,
    Timeout,
}

fn strings(j: &Json) -> Vec<String> {
    j.as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn pairs(j: &Json) -> Vec<(String, String)> {
    let pair = |p: &Json| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string()));
    j.as_array().map(|a| a.iter().filter_map(pair).collect()).unwrap_or_default()
}

static XML_ESCAPE_SET: crate::simd::ByteSet = crate::simd::ByteSet::new(&[
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0b, 0x0c, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c,
    0x1d, 0x1e, 0x1f, b'&', b'<', b'>', b'"', b'\'',
]);

fn xml_escape(s: &str) -> String {
    if !XML_ESCAPE_SET.has_any(s.as_bytes()) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

fn run_test(
    t: &TestCase,
    env: &[(String, String)],
    wrapper: &[String],
    factor: f64,
) -> (Outcome, i32, String, Duration) {
    let start = Instant::now();
    let mut full_cmd: Vec<&str> = wrapper.iter().map(String::as_str).collect();
    full_cmd.extend(t.cmd.iter().map(String::as_str));
    if full_cmd.is_empty() {
        return (Outcome::Fail, -1, "empty test command".into(), start.elapsed());
    }
    let mut c = Command::new(program_path(full_cmd[0]));
    c.args(&full_cmd[1..]).current_dir(&t.workdir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c.envs(env.iter().chain(&t.env).map(|(k, v)| (k, v)));
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => return (Outcome::Fail, -1, format!("can't run {}: {e}", full_cmd[0]), start.elapsed()),
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let streams: [Box<dyn Read + Send>; 2] =
        [Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
    for mut s in streams {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64 * 1024];
            let mut batch = Vec::new();
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                batch.extend_from_slice(&buf[..n]);
                if batch.len() >= 128 * 1024 {
                    if tx.send(std::mem::take(&mut batch)).is_err() {
                        return;
                    }
                }
            }
            if !batch.is_empty() {
                let _ = tx.send(batch);
            }
        });
    }
    drop(tx);
    let limit = t.timeout as f64 * factor;
    let mut timed_out = false;
    let mut poll_us = 250u64;
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(-1),
            Ok(None) if limit > 0.0 && start.elapsed().as_secs_f64() > limit => {
                let _ = child.kill();
                timed_out = true;
                break child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_micros(poll_us));
                poll_us = (poll_us * 2).min(5_000);
            }
            Err(_) => break -1,
        }
    };
    let time = start.elapsed();
    let mut out = Vec::new();
    // A program that the test started may still have these open: don't wait for it.
    while let Ok(b) = rx.recv_timeout(Duration::from_millis(500)) {
        out.extend_from_slice(&b);
    }
    let out = String::from_utf8_lossy(&out).replace("\r\n", "\n");
    let outcome = match (timed_out, code) {
        (true, _) => Outcome::Timeout,
        (_, 77) => Outcome::Skip,
        (_, c) if (c == 0) != t.should_fail => Outcome::Ok,
        _ => Outcome::Fail,
    };
    (outcome, code, out, time)
}

pub fn test(args: &[String]) -> Result<u8, String> {
    let mut build = absolute(".");
    let (mut suites, mut no_suites, mut names) = (Vec::new(), Vec::new(), Vec::new());
    let (mut list, mut rebuild, mut verbose, mut errors) = (false, true, false, false);
    let (mut benchmark, mut failfast, mut as_json, mut affected) = (false, false, false, false);
    let mut since_ref: Option<String> = None;
    let mut setup_name: Option<String> = None;
    let mut junit_path: Option<String> = None;
    let mut repeat: usize = 1;
    let mut jobs = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut factor: Option<f64> = None;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if let Some(v) = value_of(args, &mut i, "--suite")? {
            suites.push(v);
        } else if let Some(v) = value_of(args, &mut i, "--no-suite")? {
            no_suites.push(v);
        } else if let Some(v) = value_of(args, &mut i, "--setup")? {
            setup_name = Some(v);
        } else if let Some(v) = value_of(args, &mut i, "--junit")? {
            junit_path = Some(v);
        } else if let Some(v) = value_of(args, &mut i, "--since")? {
            affected = true;
            since_ref = Some(v);
        } else if let Some(v) = value_of(args, &mut i, "--repeat")? {
            repeat = v.parse().ok().filter(|n| *n > 0).ok_or_else(|| format!("--repeat {v}: not a positive number"))?;
        } else if let Some(v) = value_of(args, &mut i, "-j")? {
            jobs = v.parse().ok().filter(|n| *n > 0).ok_or_else(|| format!("-j {v}: not a number of tests"))?;
        } else if let Some(v) = value_of(args, &mut i, "--num-processes")? {
            jobs = v
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("--num-processes {v}: not a number of tests"))?;
        } else if let Some(v) = value_of(args, &mut i, "-t")? {
            factor = Some(v.parse().map_err(|_| format!("-t {v}: not a number"))?);
        } else if let Some(v) = value_of(args, &mut i, "--timeout-multiplier")? {
            factor = Some(v.parse().map_err(|_| format!("--timeout-multiplier {v}: not a number"))?);
        } else {
            match args[i].as_str() {
                "--list" => list = true,
                "--no-rebuild" => rebuild = false,
                "-v" | "--verbose" => verbose = true,
                "--print-errorlogs" => errors = true,
                "--benchmark" => benchmark = true,
                "--failfast" | "-x" => failfast = true,
                "--json" => as_json = true,
                "--affected" => affected = true,
                a if a.starts_with('-') => return Err(format!("test: unknown option {a}")),
                a => names.push(a.to_string()),
            }
        }
        i += 1;
    }
    let file = join(&build, "kaon-private/tests.json");
    let load = || -> Result<Json, String> {
        if let Ok(text) = read(&file) {
            return json::from_str(&text).map_err(|e| format!("{file}: {e}"));
        }
        if crate::meson_compat::is_meson_build_dir(&build) {
            return crate::meson_compat::load_meson_tests(&build);
        }
        if crate::cmake_compat::is_cmake_build_dir(&build) {
            return crate::cmake_compat::load_cmake_tests(&build);
        }
        Err(format!("{build} isn't a build folder of Kaon, Meson, or CMake"))
    };
    load()?;
    if rebuild && !list {
        let targets: Vec<String> = if is_file(&join(&build, "build.shuriken")) {
            vec!["all".into(), "kaon-test-prereq".into()]
        } else {
            vec!["all".into()]
        };
        let code = shuriken(&build, &targets)?;
        if code != 0 {
            return Ok(code);
        }
    }
    // Building may have configured again, so this is read now.
    let j = load()?;
    let project = j["project"].as_str().unwrap_or_default().to_string();
    let mut env = pairs(&j["env"]);
    let mut setups: Vec<TestSetupCfg> = Vec::new();
    for s in j["setups"].as_array().into_iter().flatten() {
        setups.push(TestSetupCfg {
            name: s["name"].as_str().unwrap_or_default().to_string(),
            env: pairs(&s["env"]),
            exe_wrapper: strings(&s["exe_wrapper"]),
            timeout_multiplier: s["timeout_multiplier"].as_f64(),
            exclude_suites: strings(&s["exclude_suites"]),
            is_default: s["is_default"] == true,
        });
    }
    let active_setup = match &setup_name {
        Some(name) => Some(setups.iter().find(|s| s.name == *name).ok_or_else(|| format!("there is no test setup `{name}`"))?),
        None => setups.iter().find(|s| s.is_default),
    };
    let mut wrapper: Vec<String> = Vec::new();
    let mut effective_factor = factor.unwrap_or(1.0);
    if let Some(s) = active_setup {
        env.extend(s.env.iter().cloned());
        wrapper = s.exe_wrapper.clone();
        if factor.is_none()
            && let Some(m) = s.timeout_multiplier
        {
            effective_factor = m;
        }
        no_suites.extend(s.exclude_suites.iter().cloned());
    }

    let mut tests: Vec<TestCase> = Vec::new();
    for t in j["tests"].as_array().into_iter().flatten() {
        let is_bench = t["is_benchmark"] == true;
        if is_bench != benchmark {
            continue;
        }
        tests.push(TestCase {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            suites: strings(&t["suites"]),
            cmd: strings(&t["cmd"]),
            env: pairs(&t["env"]),
            workdir: t["workdir"].as_str().unwrap_or_default().to_string(),
            timeout: t["timeout"].as_i64().unwrap_or(30),
            should_fail: t["should_fail"] == true,
            parallel: t["parallel"] != false,
            priority: t["priority"].as_i64().unwrap_or(0),
        });
    }
    // A suite may be given with its project, as in `project:suite`.
    let in_suite = |t: &TestCase, s: &String| {
        t.suites.iter().any(|x| x == s || format!("{project}:{x}") == *s) || *s == project
    };
    for n in &names {
        if !tests.iter().any(|t| t.name == *n) {
            return Err(format!("there is no test `{n}`"));
        }
    }
    for s in &suites {
        if !tests.iter().any(|t| in_suite(t, s)) {
            return Err(format!("there is no suite `{s}`"));
        }
    }
    tests.retain(|t| {
        (names.is_empty() || names.contains(&t.name))
            && (suites.is_empty() || suites.iter().any(|s| in_suite(t, s)))
            && !no_suites.iter().any(|s| in_suite(t, s))
    });
    if affected {
        let total_before = tests.len();
        let impacted = compute_affected_outputs(&build, since_ref.as_deref())
            .map_err(|e| format!("can't tell which tests are affected: {e}"))?;
        if !impacted.is_empty() {
            // O(1) basename index instead of O(tests * args * impacted) linear suffix scan.
            let mut by_base: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::with_capacity(impacted.len());
            for out in &impacted {
                if !out.is_empty() {
                    by_base.entry(basename(out)).or_default().push(out.as_str());
                }
            }
            tests.retain(|t| {
                t.cmd.iter().any(|arg| {
                    let norm = normalize(&slashes(arg));
                    if norm.is_empty() {
                        return false;
                    }
                    if impacted.contains(&norm) {
                        return true;
                    }
                    by_base.get(basename(&norm)).is_some_and(|cands| {
                        cands.iter().any(|out| {
                            norm.len() > out.len()
                                && norm.ends_with(out)
                                && norm.as_bytes()[norm.len() - out.len() - 1] == b'/'
                                || out.len() > norm.len()
                                    && out.ends_with(norm.as_str())
                                    && out.as_bytes()[out.len() - norm.len() - 1] == b'/'
                        })
                    })
                })
            });
        } else {
            tests.clear();
        }
        if !as_json {
            println!("{} {} of {total_before} test(s) impacted by local changes", paint("Affected:", 36), tests.len());
        }
    }
    let mut test_timings = TestTimingStore::load(&build);
    tests.sort_by_key(|t| (-t.priority, std::cmp::Reverse(test_timings.est_ms(&t.name))));
    if list {
        for t in &tests {
            let s = t.suites.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", ");
            println!("{}{}", t.name, if s.is_empty() { s } else { format!(" ({s})") });
        }
        return Ok(0);
    }

    let total = tests.len() * repeat;
    let done = AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let failed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let counts = Mutex::new([0usize; 4]);
    let log = Mutex::new(String::new());
    let records: Mutex<Vec<(String, Outcome, i32, f64, String)>> = Mutex::new(Vec::new());
    let run_start = Instant::now();
    let progress = crate::progress::ProgressTracker::new(total, std::io::IsTerminal::is_terminal(&std::io::stdout()) && !verbose && !as_json);

    let one = |t: &TestCase| {
        if failfast && stop.load(Ordering::Relaxed) {
            return;
        }
        progress.inc_active();
        let (outcome, code, out, time) = run_test(t, &env, &wrapper, effective_factor);
        progress.dec_active();
        let (text, color) = match outcome {
            Outcome::Ok => ("OK", 32),
            Outcome::Fail => ("FAIL", 31),
            Outcome::Skip => ("SKIP", 33),
            Outcome::Timeout => ("TIMEOUT", 31),
        };
        let bad = matches!(outcome, Outcome::Fail | Outcome::Timeout);
        if bad && failfast {
            stop.store(true, Ordering::Relaxed);
        }
        let note = if outcome == Outcome::Fail { format!("  exit code {code}") } else { String::new() };
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        let line = format!("{n:>4}/{total} {:<44} {:<8} {:>7.2} s{note}", t.name, text, time.as_secs_f32());
        let log_entry = format!("{line}\n$ {}\n{out}\n", t.cmd.join(" "));
        counts.lock().unwrap()[outcome as usize] += 1;
        records.lock().unwrap().push((t.name.clone(), outcome, code, time.as_secs_f64(), out.clone()));
        log.lock().unwrap().push_str(&log_entry);
        progress.record(false, false, bad);
        if !as_json && !crate::is_agent_mode() {
            if progress.is_enabled() && !bad && !verbose {
                progress.maybe_paint(&t.name);
            } else {
                let mut out_block = format!("{}\n", line.replacen(text, &paint(text, color), 1));
                if (verbose || (errors && bad)) && !out.is_empty() {
                    out_block.push_str(&out);
                    if !out_block.ends_with('\n') {
                        out_block.push('\n');
                    }
                }
                progress.emit_block(&out_block, "", Some(&t.name));
            }
        }
        if bad {
            failed.lock().unwrap().push(format!("{} ({})", t.name, text));
        }
    };

    for _ in 0..repeat {
        if failfast && stop.load(Ordering::Relaxed) {
            break;
        }
        // First those that can run together, then one at a time those that can't.
        let (together, alone): (Vec<&TestCase>, Vec<&TestCase>) = tests.iter().partition(|t| t.parallel);
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..jobs.min(together.len()) {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let Some(t) = together.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                        one(t);
                    }
                });
            }
        });
        for t in alone {
            if failfast && stop.load(Ordering::Relaxed) {
                break;
            }
            one(t);
        }
    }
    progress.finish();

    let _ = mkdir(&join(&build, "kaon-private"));
    let log_file = join(&build, "kaon-private/testlog.txt");
    std::fs::write(&log_file, log.into_inner().unwrap()).map_err(|e| format!("can't write {log_file}: {e}"))?;
    let [ok, fail, skip, timeout] = counts.into_inner().unwrap();
    let failed = failed.into_inner().unwrap();
    let mut records = records.into_inner().unwrap();
    for (name, outcome, _, secs, _) in &records {
        if *outcome != Outcome::Skip {
            let ms = (*secs * 1000.0).round().max(1.0) as u64;
            test_timings.record(name, ms);
        }
    }
    test_timings.save(&build);

    if let Some(jp) = &junit_path {
        use std::fmt::Write as _;
        let mut xml = String::new();
        writeln!(
            xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{:.3}\">",
            xml_escape(&project),
            records.len(),
            fail + timeout,
            skip,
            run_start.elapsed().as_secs_f64()
        )
        .unwrap();
        for (name, outcome, code, secs, out) in &records {
            writeln!(xml, "  <testcase name=\"{}\" time=\"{secs:.3}\">", xml_escape(name)).unwrap();
            match outcome {
                Outcome::Fail => writeln!(xml, "    <failure message=\"exit code {code}\">{}</failure>", xml_escape(out)).unwrap(),
                Outcome::Timeout => writeln!(xml, "    <failure message=\"timeout\">{}</failure>", xml_escape(out)).unwrap(),
                Outcome::Skip => writeln!(xml, "    <skipped/>").unwrap(),
                Outcome::Ok => {}
            }
            writeln!(xml, "  </testcase>").unwrap();
        }
        xml.push_str("</testsuite>\n");
        std::fs::write(jp, xml).map_err(|e| format!("can't write {jp}: {e}"))?;
    }

    if crate::is_agent_mode() && !as_json {
        let dur = (run_start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        let fail_items: Vec<Json> = records
            .iter()
            .filter(|(_, outcome, _, _, _)| matches!(outcome, Outcome::Fail | Outcome::Timeout))
            .map(|(name, outcome, code, secs, out)| {
                let status = if *outcome == Outcome::Timeout { "timeout" } else { "fail" };
                json!({
                    "name": name,
                    "status": status,
                    "exit_code": *code as i64,
                    "duration_s": (secs * 1000.0).round() / 1000.0,
                    "output": crate::tail_compact(out, 4096),
                })
            })
            .collect();
        if fail_items.is_empty() {
            println!(
                "{}",
                json!({
                    "kaon": "test",
                    "project": project,
                    "ok": ok as i64,
                    "failed": fail as i64,
                    "skipped": skip as i64,
                    "timeout": timeout as i64,
                    "duration_s": dur,
                })
            );
        } else {
            println!(
                "{}",
                json!({
                    "kaon": "test",
                    "project": project,
                    "ok": ok as i64,
                    "failed": fail as i64,
                    "skipped": skip as i64,
                    "timeout": timeout as i64,
                    "duration_s": dur,
                    "log": log_file,
                    "failures": fail_items,
                })
            );
        }
        return Ok(u8::from(!failed.is_empty()));
    }

    if as_json {
        let items: Vec<Json> = records
            .iter()
            .map(|(name, outcome, code, secs, _)| {
                let status = match outcome {
                    Outcome::Ok => "ok",
                    Outcome::Fail => "fail",
                    Outcome::Skip => "skip",
                    Outcome::Timeout => "timeout",
                };
                json!({"name": name, "status": status, "exit_code": code, "duration_s": secs})
            })
            .collect();
        println!(
            "{:#}",
            json!({
                "project": project,
                "ok": ok,
                "failed": fail,
                "skipped": skip,
                "timeout": timeout,
                "duration_s": run_start.elapsed().as_secs_f64(),
                "tests": items,
            })
        );
        return Ok(u8::from(!failed.is_empty()));
    }

    println!("\nOk: {ok}  Failed: {fail}  Skipped: {skip}  Timed out: {timeout}\nLog: {log_file}");
    if records.len() > 3 {
        records.sort_by(|a, b| b.3.total_cmp(&a.3));
        let top: Vec<String> = records.iter().take(3).map(|(n, _, _, s, _)| format!("{n} ({s:.2}s)")).collect();
        println!("Slowest: {}", top.join(", "));
    }
    for f in &failed {
        println!("  {}", paint(f, 31));
    }
    Ok(u8::from(!failed.is_empty()))
}

/// Computes the set of build outputs transitively affected by git/working-tree edits using `.kaon_deps` + DAG.
/// Without an answer from git, this is an error: no tests at all would look as if they passed.
fn compute_affected_outputs(build: &str, since_ref: Option<&str>) -> Result<std::collections::HashSet<String>, String> {
    use std::collections::{HashMap, HashSet};
    let state = crate::State::load(build)?;
    let mut changed = crate::backend::git_dirty_files(&state.src)?;
    if let Some(git_ref) = since_ref {
        changed.extend(crate::backend::git_changed_since(&state.src, git_ref)?);
    }
    if changed.is_empty() {
        return Ok(HashSet::new());
    }
    let graph = crate::exec::load_graph(build)?;
    let raw_deps = crate::exec::load_deps_raw(build);

    let matches_changed = |p: &str| -> bool {
        let abs = if is_abs(p) { normalize(&slashes(p)) } else { normalize(&slashes(&join(build, p))) };
        changed.contains(&abs)
    };

    let out_keys: Vec<&str> = graph
        .edges
        .iter()
        .map(|e| e.outputs.first().map_or("", String::as_str))
        .collect();
    let header_hits = crate::exec::deps_any_hit(&raw_deps, &out_keys, |h| matches_changed(h));

    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut dirty_edges: HashSet<usize> = HashSet::new();
    let mut queue: Vec<usize> = Vec::new();

    for (eid, e) in graph.edges.iter().enumerate() {
        for inp in e.all_inputs() {
            if let Some(&dep_eid) = graph.out_to_edge.get(inp) {
                dependents.entry(dep_eid).or_default().push(eid);
            }
        }
        let direct_hit = e.non_order_inputs().any(|inp| matches_changed(inp));
        if direct_hit || header_hits[eid] {
            if dirty_edges.insert(eid) {
                queue.push(eid);
            }
        }
    }
    while let Some(u) = queue.pop() {
        if let Some(cs) = dependents.get(&u) {
            for &v in cs {
                if dirty_edges.insert(v) {
                    queue.push(v);
                }
            }
        }
    }
    let mut impacted = HashSet::new();
    for eid in dirty_edges {
        for o in graph.edges[eid].all_outputs() {
            impacted.insert(normalize(&slashes(&join(build, o))));
            impacted.insert(o.clone());
        }
    }
    Ok(impacted)
}

/// `kaon ide [-C BUILD_FOLDER | BUILD_FOLDER]` — syncs `compile_commands.json` and `rust-project.json` to project root.
pub fn ide(args: &[String]) -> Result<u8, String> {
    let mut build = String::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if args[i].starts_with('-') {
            return Err(format!("ide: unknown option {}", args[i]));
        } else if build.is_empty() {
            build = absolute(&args[i]);
        } else {
            return Err(format!("ide: unexpected argument {}", args[i]));
        }
        i += 1;
    }
    if build.is_empty() {
        build = absolute(".");
    }
    let state = crate::State::load(&build)?;
    let mut synced = 0usize;
    for fname in ["compile_commands.json", "rust-project.json"] {
        let src_file = join(&build, fname);
        if is_file(&src_file) {
            let dst_file = join(&state.src, fname);
            let data = std::fs::read_to_string(&src_file).map_err(|e| format!("can't read {src_file}: {e}"))?;
            write_if_changed(&dst_file, &data)?;
            println!("{} {dst_file} <- {src_file}", paint("Synced", 32));
            synced += 1;
        }
    }
    if synced == 0 {
        return Err(format!("no compile_commands.json or rust-project.json found in {build}"));
    }
    Ok(0)
}

/// `kaon watch [-C BUILD_FOLDER | BUILD_FOLDER] [--test] [--affected] [--poll] [--interval MS] [--once]`
pub fn watch(args: &[String]) -> Result<u8, String> {
    let mut build = String::new();
    let mut run_tests = false;
    let mut affected_only = false;
    let mut force_poll = false;
    let mut once = false;
    let mut interval_ms: u64 = 250;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if let Some(v) = value_of(args, &mut i, "--interval")? {
            interval_ms = v.parse().ok().filter(|n| *n >= 20).ok_or_else(|| format!("--interval {v}: must be >= 20 ms"))?;
        } else {
            match args[i].as_str() {
                "--test" | "-t" => run_tests = true,
                "--affected" => {
                    run_tests = true;
                    affected_only = true;
                }
                "--poll" => force_poll = true,
                "--once" => once = true,
                a if a.starts_with('-') => return Err(format!("watch: unknown option {a}")),
                a if build.is_empty() => build = absolute(a),
                a => return Err(format!("watch: unexpected argument {a}")),
            }
        }
        i += 1;
    }
    if build.is_empty() {
        build = absolute(".");
    }
    let state = crate::State::load(&build)?;

    let collect_files = |build: &str| -> Result<(Vec<String>, Vec<String>), String> {
        let meta = crate::introspect::load_introspect(build)?;
        let mut buildsys: Vec<String> = meta["buildsystem_files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        buildsys.sort();
        buildsys.dedup();
        let mut sources: Vec<String> = Vec::new();
        for t in meta["targets"].as_array().into_iter().flatten() {
            for s in t["sources"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                if !s.starts_with(build) {
                    sources.push(s.to_string());
                }
            }
        }
        sources.sort();
        sources.dedup();
        Ok((buildsys, sources))
    };

    let (mut buildsys, mut sources) = collect_files(&build)?;
    let use_native = !force_poll && crate::watch_os::native_watch_supported();
    let mode_label = if use_native { "native OS events".to_string() } else { format!("poll {interval_ms}ms") };
    println!(
        "{} {} buildsystem file(s) and {} source file(s) in {build} ({mode_label}{})",
        paint("Watching", 32),
        buildsys.len(),
        sources.len(),
        if run_tests { if affected_only { ", +test --affected" } else { ", +test" } } else { "" }
    );
    if once {
        return Ok(0);
    }

    let mtime_of = |path: &str| -> Option<std::time::SystemTime> {
        std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
    };
    let snapshot = |files: &[String]| -> Vec<(String, Option<std::time::SystemTime>)> {
        files.iter().map(|f| (f.clone(), mtime_of(f))).collect()
    };
    let mut snap_bs = snapshot(&buildsys);
    let mut snap_src = snapshot(&sources);
    let me = std::env::current_exe().map_err(|e| format!("can't locate kaon executable: {e}"))?;
    let mut watcher = if use_native { crate::watch_os::OsWatcher::new(&state.src).ok() } else { None };
    let build_norm = normalize(&slashes(&build)).trim_end_matches('/').to_string();
    let build_prefix = format!("{build_norm}/");
    let in_build = |p: &str| {
        if cfg!(windows) {
            let pl = p.to_ascii_lowercase();
            let bn = build_norm.to_ascii_lowercase();
            let bp = build_prefix.to_ascii_lowercase();
            pl == bn || pl.starts_with(&bp)
        } else {
            p == build_norm || p.starts_with(&build_prefix)
        }
    };
    let in_git = |p: &str| {
        if cfg!(windows) {
            p.to_ascii_lowercase().contains("/.git/")
        } else {
            p.contains("/.git/")
        }
    };

    loop {
        let (bs_changed, src_changed) = if let Some(w) = watcher.as_mut() {
            match w.wait_for_change(80) {
                Ok(events) => {
                    let relevant: Vec<&String> = events
                        .iter()
                        .filter(|p| p.as_str() == "*" || (!in_build(p) && !in_git(p)))
                        .collect();
                    if relevant.is_empty() {
                        continue;
                    }
                    let bs = relevant.iter().any(|p| {
                        buildsys.iter().any(|b| b == *p)
                            || p.ends_with("kaon.build")
                            || p.ends_with("kaon.options")
                            || p.ends_with("meson.build")
                            || p.ends_with("meson.options")
                            || p.ends_with("meson_options.txt")
                            || p.ends_with("CMakeLists.txt")
                            || p.ends_with(".cmake")
                    });
                    (bs, !bs)
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(interval_ms));
                    let next_bs = snapshot(&buildsys);
                    let next_src = snapshot(&sources);
                    let res = (next_bs != snap_bs, next_src != snap_src);
                    snap_bs = next_bs;
                    snap_src = next_src;
                    res
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(interval_ms));
            let next_bs = snapshot(&buildsys);
            let next_src = snapshot(&sources);
            let res = (next_bs != snap_bs, next_src != snap_src);
            snap_bs = next_bs;
            snap_src = next_src;
            res
        };
        if !bs_changed && !src_changed {
            continue;
        }
        if bs_changed {
            let is_external_ninja = !is_file(&join(&build, "kaon-private/setup.json"))
                && (crate::meson_compat::is_meson_build_dir(&build) || crate::cmake_compat::is_cmake_build_dir(&build));
            if !is_external_ninja {
                println!("\n{} buildsystem change detected, reconfiguring...", paint("[watch]", 36));
                let st = Command::new(&me).args(["regenerate", &build]).status().map_err(|e| format!("regenerate: {e}"))?;
                if !st.success() {
                    eprintln!("{} reconfigure failed", paint("[watch]", 31));
                    continue;
                }
            } else {
                println!("\n{} buildsystem change detected, rebuilding (auto-regenerate)...", paint("[watch]", 36));
            }
            if let Ok((new_bs, new_src)) = collect_files(&build) {
                buildsys = new_bs;
                sources = new_src;
                snap_bs = snapshot(&buildsys);
                snap_src = snapshot(&sources);
            }
        } else {
            println!("\n{} source change detected, rebuilding in-process...", paint("[watch]", 36));
        }

        let mut build_ok = true;
        match shuriken(&build, &[]) {
            Ok(0) => {}
            Ok(code) => {
                eprintln!("{} build failed (exit {code})", paint("[watch]", 31));
                build_ok = false;
            }
            Err(e) => {
                eprintln!("{} {e}", paint("[watch]", 31));
                build_ok = false;
            }
        }
        if build_ok && run_tests {
            let mut targs = vec!["-C".into(), build.clone(), "--no-rebuild".into()];
            if affected_only {
                targs.push("--affected".into());
            }
            let _ = test(&targs);
        }
    }
}

/// Persistent EWMA per-test duration store (`<build>/.kaon/test_timings.txt`) used for
/// Longest-Processing-Time (LPT) parallel test scheduling so the slowest tests launch first.
#[derive(Clone, Debug, Default)]
pub struct TestTimingStore {
    pub entries: std::collections::HashMap<String, u64>,
}

impl TestTimingStore {
    pub fn load(build_dir: &str) -> Self {
        let path = join(&join(build_dir, ".kaon"), "test_timings.txt");
        let mut entries = std::collections::HashMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some((name, ms_s)) = line.split_once('\t') {
                    if let Ok(ms) = ms_s.parse::<u64>() {
                        entries.insert(name.to_string(), ms);
                    }
                }
            }
        }
        Self { entries }
    }

    #[inline]
    pub fn est_ms(&self, name: &str) -> u64 {
        self.entries.get(name).copied().unwrap_or(0)
    }

    pub fn record(&mut self, name: &str, duration_ms: u64) {
        let cur = self.entries.entry(name.to_string()).or_insert(0);
        *cur = if *cur == 0 { duration_ms } else { (*cur * 3 + duration_ms) / 4 };
    }

    pub fn save(&self, build_dir: &str) {
        let dir = join(build_dir, ".kaon");
        let _ = mkdir(&dir);
        let path = join(&dir, "test_timings.txt");
        let mut rows: Vec<(&String, &u64)> = self.entries.iter().collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        let body: String = rows.into_iter().map(|(k, v)| format!("{k}\t{v}\n")).collect();
        let _ = std::fs::write(&path, body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timing_store_ewma_persistence_and_lpt_ordering() {
        let dir = normalize(&slashes(&format!(
            "{}/kaon_runner_lpt_{}",
            std::env::temp_dir().display(),
            std::process::id()
        )));
        let _ = std::fs::remove_dir_all(&dir);
        mkdir(&dir).unwrap();

        let mut store = TestTimingStore::default();
        store.record("fast_unit", 20);
        store.record("slow_integration", 4000);
        store.record("slow_integration", 2000); // EWMA: (4000*3 + 2000)/4 = 3500
        assert_eq!(store.est_ms("slow_integration"), 3500);
        store.save(&dir);

        let loaded = TestTimingStore::load(&dir);
        assert_eq!(loaded.est_ms("fast_unit"), 20);
        assert_eq!(loaded.est_ms("slow_integration"), 3500);
        assert_eq!(loaded.est_ms("unseen"), 0);

        let mut names = vec![("fast_unit", 0i64), ("unseen", 0), ("slow_integration", 0), ("high_prio", 10)];
        names.sort_by_key(|(n, prio)| (-*prio, std::cmp::Reverse(loaded.est_ms(n))));
        assert_eq!(names[0].0, "high_prio");
        assert_eq!(names[1].0, "slow_integration");
        assert_eq!(names[2].0, "fast_unit");
        assert_eq!(names[3].0, "unseen");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
