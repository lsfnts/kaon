//! Runs Shuriken, tests, and commands that need an environment or files for their input and output.

use crate::util::*;
use crate::{paint, value_of};
use serde_json::Value as Json;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

fn find_shuriken() -> Result<String, String> {
    if let Ok(s) = std::env::var("SHURIKEN") {
        return which(&s).ok_or_else(|| format!("the program {s} in the variable SHURIKEN doesn't exist"));
    }
    which("shuriken").ok_or_else(|| {
        "shuriken isn't in PATH. Get it from https://github.com/lsfnts/shuriken, or set the variable SHURIKEN".into()
    })
}

pub fn shuriken(build: &str, args: &[String]) -> Result<u8, String> {
    if !is_file(&join(build, "build.shuriken")) {
        return Err(format!("{build} isn't a build folder of Kaon"));
    }
    let status = Command::new(find_shuriken()?).arg("-C").arg(build).args(args).status();
    let code = status.map_err(|e| format!("can't run shuriken: {e}"))?.code().unwrap_or(1);
    Ok(u8::try_from(code).unwrap_or(1))
}

/// Housekeeping, which the build works without.
pub fn shuriken_quiet(build: &str, args: &[&str]) {
    if let Ok(s) = find_shuriken() {
        let null = Stdio::null;
        let _ = Command::new(s).arg("-C").arg(build).args(args).stdout(null()).stderr(null()).status();
    }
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
    let mut c = Command::new(which(program).unwrap_or_else(|| program.clone()));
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

fn run_test(t: &TestCase, env: &[(String, String)], factor: f64) -> (Outcome, i32, String, Duration) {
    let start = Instant::now();
    let mut c = Command::new(&t.cmd[0]);
    c.args(&t.cmd[1..]).current_dir(&t.workdir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c.envs(env.iter().chain(&t.env).map(|(k, v)| (k, v)));
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => return (Outcome::Fail, -1, format!("can't run {}: {e}", t.cmd[0]), start.elapsed()),
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let mut readers = Vec::new();
    let streams: [Box<dyn Read + Send>; 2] =
        [Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
    for mut s in streams {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);
    let limit = t.timeout as f64 * factor;
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(-1),
            Ok(None) if limit > 0.0 && start.elapsed().as_secs_f64() > limit => {
                let _ = child.kill();
                timed_out = true;
                break child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break -1,
        }
    };
    let time = start.elapsed();
    let mut out = Vec::new();
    // A program that the test started may still have these open: don't wait for it.
    while let Ok(b) = rx.recv_timeout(Duration::from_millis(500)) {
        out.extend(b);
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
    let mut jobs = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut factor = 1.0;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else if let Some(v) = value_of(args, &mut i, "--suite")? {
            suites.push(v);
        } else if let Some(v) = value_of(args, &mut i, "--no-suite")? {
            no_suites.push(v);
        } else if let Some(v) =
            value_of(args, &mut i, "-j")?.or(value_of(args, &mut i, "--num-processes")?)
        {
            jobs = v.parse().ok().filter(|n| *n > 0).ok_or_else(|| format!("-j {v}: not a number of tests"))?;
        } else if let Some(v) =
            value_of(args, &mut i, "-t")?.or(value_of(args, &mut i, "--timeout-multiplier")?)
        {
            factor = v.parse().map_err(|_| format!("-t {v}: not a number"))?;
        } else {
            match args[i].as_str() {
                "--list" => list = true,
                "--no-rebuild" => rebuild = false,
                "-v" | "--verbose" => verbose = true,
                "--print-errorlogs" => errors = true,
                a if a.starts_with('-') => return Err(format!("test: unknown option {a}")),
                a => names.push(a.to_string()),
            }
        }
        i += 1;
    }
    let file = join(&build, "kaon-private/tests.json");
    let load = || -> Result<Json, String> {
        let text = read(&file).map_err(|_| format!("{build} isn't a build folder of Kaon"))?;
        serde_json::from_str(&text).map_err(|e| format!("{file}: {e}"))
    };
    load()?;
    if rebuild && !list {
        let code = shuriken(&build, &["all".into(), "kaon-test-prereq".into()])?;
        if code != 0 {
            return Ok(code);
        }
    }
    // Building may have configured again, so this is read now.
    let j = load()?;
    let project = j["project"].as_str().unwrap_or_default().to_string();
    let env = pairs(&j["env"]);
    let mut tests: Vec<TestCase> = Vec::new();
    for t in j["tests"].as_array().into_iter().flatten() {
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
    tests.sort_by_key(|t| -t.priority);
    if list {
        for t in &tests {
            let s = t.suites.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", ");
            println!("{}{}", t.name, if s.is_empty() { s } else { format!(" ({s})") });
        }
        return Ok(0);
    }

    let total = tests.len();
    let done = AtomicUsize::new(0);
    let failed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let counts = Mutex::new([0usize; 4]);
    let log = Mutex::new(String::new());
    let one = |t: &TestCase| {
        let (outcome, code, out, time) = run_test(t, &env, factor);
        let (text, color) = match outcome {
            Outcome::Ok => ("OK", 32),
            Outcome::Fail => ("FAIL", 31),
            Outcome::Skip => ("SKIP", 33),
            Outcome::Timeout => ("TIMEOUT", 31),
        };
        let bad = matches!(outcome, Outcome::Fail | Outcome::Timeout);
        let note = if outcome == Outcome::Fail { format!("  exit code {code}") } else { String::new() };
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        let line = format!("{n:>4}/{total} {:<44} {:<8} {:>7.2} s{note}", t.name, text, time.as_secs_f32());
        counts.lock().unwrap()[outcome as usize] += 1;
        let mut log = log.lock().unwrap();
        *log += &format!("{line}\n$ {}\n{out}\n", t.cmd.join(" "));
        println!("{}", line.replacen(text, &paint(text, color), 1));
        if verbose || errors && bad {
            print!("{out}");
            let _ = std::io::stdout().flush();
        }
        if bad {
            failed.lock().unwrap().push(format!("{} ({})", t.name, text));
        }
    };
    // First those that can run together, then one at a time those that can't.
    let (together, alone): (Vec<&TestCase>, Vec<&TestCase>) = tests.iter().partition(|t| t.parallel);
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..jobs.min(together.len()) {
            s.spawn(|| {
                while let Some(t) = together.get(next.fetch_add(1, Ordering::Relaxed)) {
                    one(t);
                }
            });
        }
    });
    alone.into_iter().for_each(one);

    let log_file = join(&build, "kaon-private/testlog.txt");
    std::fs::write(&log_file, log.into_inner().unwrap()).map_err(|e| format!("can't write {log_file}: {e}"))?;
    let [ok, fail, skip, timeout] = counts.into_inner().unwrap();
    println!("\nOk: {ok}  Failed: {fail}  Skipped: {skip}  Timed out: {timeout}\nLog: {log_file}");
    let failed = failed.into_inner().unwrap();
    for f in &failed {
        println!("  {}", paint(f, 31));
    }
    Ok(u8::from(!failed.is_empty()))
}
