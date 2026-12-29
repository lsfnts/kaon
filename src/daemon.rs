//! Zero-dependency resident build daemon (`kaon daemon start|stop|status [-C BUILD]`).
//!
//! Keeps the `BuildGraph` warm in RAM and subscribes to native OS filesystem events
//! (`ReadDirectoryChangesW` on Windows, `inotify` on Linux via `watch_os::OsWatcher`).
//!
//! Protocol (newline-delimited JSON over loopback `127.0.0.1:<ephemeral_port>`):
//! - `check`: O(1) zero-stat up-to-date query (< 1 ms) returning `{clean, gen, dirty_count}`.
//! - `begin_build`: marks an active build so build-dir output writes don't self-invalidate,
//!   while edits to source files outside `build_dir` still bump the monotonic `gen` counter.
//! - `end_build`: finalizes a build; if `ok && gen == current_gen`, records `targets` as clean.
//! - `invalidate`: clears clean state (used by `--clean` / `-t clean`).
//! - `status`: returns daemon PID, watched root, graph edge count, uptime, and O(1) no-op hits.
//! - `stop`: shuts down the daemon cleanly and removes `<build>/.kaon_daemon`.

use crate::exec::{self, BuildGraph};
use crate::json::{self, Value as Json};
use crate::util::{absolute, join, normalize, slashes};
use crate::watch_os::OsWatcher;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAEMON_FILE: &str = ".kaon_daemon";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonInfo {
    pub port: u16,
    pub pid: u32,
    pub token: String,
    pub src: String,
    pub build: String,
}

impl DaemonInfo {
    pub fn path(build_dir: &str) -> String {
        join(build_dir, DAEMON_FILE)
    }

    pub fn read(build_dir: &str) -> Option<Self> {
        let text = fs::read_to_string(Self::path(build_dir)).ok()?;
        let v: Json = json::from_str(&text).ok()?;
        let port = u16::try_from(v.get("port")?.as_i64()?).ok()?;
        let pid = u32::try_from(v.get("pid")?.as_i64()?).ok()?;
        let token = v.get("token")?.as_str()?.to_string();
        let src = v.get("src")?.as_str()?.to_string();
        let build = v.get("build")?.as_str()?.to_string();
        Some(Self { port, pid, token, src, build })
    }

    pub fn write(&self, build_dir: &str) -> Result<(), String> {
        let body = json!({
            "port": self.port as i64,
            "pid": self.pid as i64,
            "token": self.token,
            "src": self.src,
            "build": self.build,
        })
        .to_string();
        let dst = Self::path(build_dir);
        let tmp = format!("{dst}.tmp.{}", std::process::id());
        fs::write(&tmp, &body).map_err(|e| format!("can't write {tmp}: {e}"))?;
        if fs::rename(&tmp, &dst).is_err() {
            let _ = fs::remove_file(&tmp);
            fs::write(&dst, &body).map_err(|e| format!("can't write {dst}: {e}"))?;
        }
        Ok(())
    }

    pub fn remove(build_dir: &str) {
        let _ = fs::remove_file(Self::path(build_dir));
    }
}

fn gen_token() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let pid = std::process::id() as u64;
    let mixed = nanos.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ pid.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    format!("{mixed:016x}")
}

fn file_mtime_ns(path: &str) -> Option<u64> {
    let mt = fs::metadata(path).ok()?.modified().ok()?;
    Some(mt.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64))
}

fn is_path_under(path: &str, dir: &str) -> bool {
    let p = normalize(&slashes(path));
    let d = normalize(&slashes(dir));
    let d_trim = d.trim_end_matches('/');
    if cfg!(windows) {
        let pl = p.to_ascii_lowercase();
        let dl = d_trim.to_ascii_lowercase();
        pl == dl || pl.starts_with(&format!("{dl}/"))
    } else {
        p == d_trim || p.starts_with(&format!("{d_trim}/"))
    }
}

fn is_ignored_watcher_path(path: &str, build_dir: &str) -> bool {
    let p = normalize(&slashes(path));
    if p.contains("/.git/") || p.ends_with("/.git") {
        return true;
    }
    if is_path_under(&p, build_dir) {
        let base = p.rsplit('/').next().unwrap_or("");
        if base == DAEMON_FILE || base.starts_with(".kaon_daemon.tmp") {
            return true;
        }
    }
    false
}

struct DaemonState {
    build_dir: String,
    src_dir: String,
    graph: Option<BuildGraph>,
    buildfile_mtime: Option<u64>,
    generation: u64,
    dirty_paths: HashSet<String>,
    overflow: bool,
    build_in_progress: bool,
    clean_targets: HashSet<Vec<String>>,
    watcher_ok: bool,
    builds_served: u64,
    noop_hits: u64,
    started_at: Instant,
}

impl DaemonState {
    fn new(build_dir: String, src_dir: String) -> Self {
        let bf = join(&build_dir, "build.shuriken");
        let buildfile_mtime = file_mtime_ns(&bf);
        let graph = exec::load_graph(&build_dir).ok();
        Self {
            build_dir,
            src_dir,
            graph,
            buildfile_mtime,
            generation: 1,
            dirty_paths: HashSet::new(),
            overflow: false,
            build_in_progress: false,
            clean_targets: HashSet::new(),
            watcher_ok: false,
            builds_served: 0,
            noop_hits: 0,
            started_at: Instant::now(),
        }
    }

    fn note_fs_events(&mut self, paths: &[String]) {
        let mut changed = false;
        for raw in paths {
            if raw == "*" {
                self.overflow = true;
                self.clean_targets.clear();
                self.generation = self.generation.wrapping_add(1);
                return;
            }
            if is_ignored_watcher_path(raw, &self.build_dir) {
                continue;
            }
            if self.build_in_progress && is_path_under(raw, &self.build_dir) {
                continue;
            }
            self.dirty_paths.insert(normalize(&slashes(raw)));
            changed = true;
        }
        if changed {
            self.clean_targets.clear();
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn check_buildfile_fresh(&mut self) {
        let bf = join(&self.build_dir, "build.shuriken");
        let cur = file_mtime_ns(&bf);
        if cur != self.buildfile_mtime {
            self.buildfile_mtime = cur;
            self.graph = exec::load_graph(&self.build_dir).ok();
            self.clean_targets.clear();
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

fn spawn_watcher_thread(root: String, state: Arc<Mutex<DaemonState>>, shutdown: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let Ok(mut watcher) = OsWatcher::new(&root) else {
            return;
        };
        if let Ok(mut st) = state.lock() {
            st.watcher_ok = true;
        }
        while !shutdown.load(Ordering::Relaxed) {
            match watcher.wait_for_change(30) {
                Ok(paths) => {
                    if shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(mut st) = state.lock() {
                        st.note_fs_events(&paths);
                    }
                }
                Err(_) => {
                    if let Ok(mut st) = state.lock() {
                        st.watcher_ok = false;
                        st.clean_targets.clear();
                        st.generation = st.generation.wrapping_add(1);
                    }
                    break;
                }
            }
        }
    });
}

fn handle_request(
    req: &Json,
    token: &str,
    state: &Arc<Mutex<DaemonState>>,
    shutdown: &Arc<AtomicBool>,
) -> Json {
    if req.get("token").and_then(|v| v.as_str()) != Some(token) {
        return json!({"ok": false, "error": "unauthorized"});
    }
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
    match op {
        "status" => {
            let mut st = state.lock().unwrap();
            st.check_buildfile_fresh();
            json!({
                "ok": true,
                "pid": std::process::id() as i64,
                "build": st.build_dir,
                "src": st.src_dir,
                "edges": st.graph.as_ref().map_or(0, |g| g.edges.len()) as i64,
                "watching": st.watcher_ok,
                "gen": st.generation as i64,
                "dirty_files": st.dirty_paths.len() as i64,
                "clean_target_sets": st.clean_targets.len() as i64,
                "builds_served": st.builds_served as i64,
                "noop_hits": st.noop_hits as i64,
                "uptime_s": st.started_at.elapsed().as_secs() as i64,
            })
        }
        "stop" => {
            shutdown.store(true, Ordering::SeqCst);
            json!({"ok": true})
        }
        "invalidate" => {
            let mut st = state.lock().unwrap();
            st.clean_targets.clear();
            st.dirty_paths.clear();
            st.overflow = false;
            st.build_in_progress = false;
            st.generation = st.generation.wrapping_add(1);
            json!({"ok": true, "gen": st.generation as i64})
        }
        "check" => {
            let targets: Vec<String> = req
                .get("targets")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let mut st = state.lock().unwrap();
            st.check_buildfile_fresh();
            let is_clean = st.watcher_ok
                && !st.overflow
                && !st.build_in_progress
                && st.dirty_paths.is_empty()
                && st.clean_targets.contains(&targets);
            if is_clean {
                st.noop_hits += 1;
                st.builds_served += 1;
            }
            json!({
                "ok": true,
                "clean": is_clean,
                "gen": st.generation as i64,
                "dirty_count": st.dirty_paths.len() as i64,
                "watching": st.watcher_ok,
            })
        }
        "begin_build" => {
            let mut st = state.lock().unwrap();
            st.check_buildfile_fresh();
            st.build_in_progress = true;
            st.dirty_paths.clear();
            st.overflow = false;
            st.builds_served += 1;
            json!({"ok": true, "gen": st.generation as i64})
        }
        "end_build" => {
            let ok = req.get("build_ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let req_gen = req.get("gen").and_then(|v| v.as_i64()).unwrap_or(-1) as u64;
            let targets: Vec<String> = req
                .get("targets")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let mut st = state.lock().unwrap();
            st.build_in_progress = false;
            st.check_buildfile_fresh();
            let marked = if ok && st.watcher_ok && !st.overflow && st.dirty_paths.is_empty() && st.generation == req_gen {
                st.clean_targets.insert(targets);
                true
            } else {
                false
            };
            json!({"ok": true, "marked_clean": marked, "gen": st.generation as i64})
        }
        _ => json!({"ok": false, "error": format!("unknown op `{op}`")}),
    }
}

/// Run the daemon server loop in the current process (used by `kaon daemon --foreground`).
pub fn serve_foreground(build_dir: &str) -> Result<u8, String> {
    let build = normalize(&slashes(&absolute(build_dir)));
    let src = crate::State::load(&build)
        .map(|s| normalize(&slashes(&s.src)))
        .unwrap_or_else(|_| build.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("kaon daemon: bind 127.0.0.1:0 failed: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("kaon daemon: local_addr failed: {e}"))?
        .port();
    let _ = listener.set_nonblocking(true);

    let token = gen_token();
    let info = DaemonInfo {
        port,
        pid: std::process::id(),
        token: token.clone(),
        src: src.clone(),
        build: build.clone(),
    };
    info.write(&build)?;

    let state = Arc::new(Mutex::new(DaemonState::new(build.clone(), src.clone())));
    let shutdown = Arc::new(AtomicBool::new(false));

    // Watch `src` (which also covers `build` if `build` is inside `src`); watch `build` too if separate.
    spawn_watcher_thread(src.clone(), Arc::clone(&state), Arc::clone(&shutdown));
    if !is_path_under(&build, &src) {
        spawn_watcher_thread(build.clone(), Arc::clone(&state), Arc::clone(&shutdown));
    }

    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                let mut reader = BufReader::new(&stream);
                if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                    let resp = match json::from_str(line.trim()) {
                        Ok(req) => handle_request(&req, &token, &state, &shutdown),
                        Err(e) => json!({"ok": false, "error": format!("bad json: {e}")}),
                    };
                    let _ = writeln!(stream, "{resp}");
                    let _ = stream.flush();
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(8));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }

    DaemonInfo::remove(&build);
    Ok(0)
}

fn rpc(info: &DaemonInfo, mut req: Json) -> Option<Json> {
    if let Some(obj) = req.as_object_mut() {
        obj.insert("token".into(), Json::String(info.token.clone()));
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(150)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    writeln!(stream, "{req}").ok()?;
    stream.flush().ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    json::from_str(line.trim()).ok()
}

/// Transparent client hook for `kaon compile`:
/// 1. If no live daemon is running for `build_dir`, returns `None` (caller runs normal build).
/// 2. If `args` is a clean/subtool/dry-run, invalidates the daemon's clean state and returns `None`.
/// 3. If the daemon confirms O(1) zero-stat clean state, prints up-to-date and returns `Some(Ok(0))` in < 1 ms!
/// 4. Otherwise marks `begin_build`, runs the build in the user's own terminal (full TTY/progress fidelity),
///    and reports `end_build` with the generation stamp so subsequent builds hit the O(1) fast path.
pub fn try_compile_with_daemon(build_dir: &str, pass: &[String]) -> Option<Result<u8, String>> {
    let info = DaemonInfo::read(build_dir)?;
    let opt = exec::parse_exec_args(pass).ok()?;
    if opt.subtool.is_some() || opt.dry_run {
        if opt.subtool.as_deref().is_some_and(|t| t == "clean" || t == "cleandead") {
            let _ = rpc(&info, json!({"op": "invalidate"}));
        }
        return None;
    }

    let t0 = Instant::now();
    let targets_json = Json::Array(opt.targets.iter().cloned().map(Json::String).collect());
    let Some(check) = rpc(&info, json!({"op": "check", "targets": targets_json.clone()})) else {
        // Stale `.kaon_daemon` from a dead process — clean it up and fall back seamlessly.
        DaemonInfo::remove(build_dir);
        return None;
    };
    if !check.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        return None;
    }
    if check.get("clean").and_then(|v| v.as_bool()).unwrap_or(false) {
        let elapsed_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        if crate::is_agent_mode() {
            println!(
                "{}",
                json!({
                    "kaon": "build",
                    "ok": true,
                    "steps": 0,
                    "up_to_date": true,
                    "daemon_noop": true,
                    "elapsed_ms": elapsed_ms,
                })
            );
        } else {
            println!("kaon: no work to do (daemon O(1) zero-stat, {elapsed_ms:.2} ms).");
        }
        return Some(Ok(0));
    }

    // Dirty: run the real build in the user's terminal while bracketing with generation-stamped begin/end.
    let begin = rpc(&info, json!({"op": "begin_build"}));
    let start_gen = begin.as_ref().and_then(|v| v.get("gen")).and_then(|v| v.as_i64()).unwrap_or(-1);
    let result = crate::runner::shuriken(build_dir, pass);
    let build_ok = matches!(result, Ok(0));
    let _ = rpc(
        &info,
        json!({
            "op": "end_build",
            "build_ok": build_ok,
            "gen": start_gen,
            "targets": targets_json,
        }),
    );
    Some(result)
}

/// Spawn a detached background `kaon daemon --foreground -C <build>` process.
fn start_background(build_dir: &str) -> Result<u8, String> {
    let build = normalize(&slashes(&absolute(build_dir)));
    if let Some(info) = DaemonInfo::read(&build)
        && let Some(st) = rpc(&info, json!({"op": "status"}))
        && st.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
    {
        if crate::is_agent_mode() {
            println!("{st}");
        } else {
            println!("kaon daemon: already running for {build} (pid {}, port {}).", info.pid, info.port);
        }
        return Ok(0);
    }
    DaemonInfo::remove(&build);

    let exe = std::env::current_exe().map_err(|e| format!("can't locate kaon binary: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["daemon", "--foreground", "-C", &build])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| format!("failed to start kaon daemon: {e}"))?;

    // Wait up to 2 s for `.kaon_daemon` to come online and answer `status`.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(info) = DaemonInfo::read(&build)
            && let Some(st) = rpc(&info, json!({"op": "status"}))
            && st.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
        {
            if crate::is_agent_mode() {
                println!("{st}");
            } else {
                let edges = st.get("edges").and_then(|v| v.as_i64()).unwrap_or(0);
                println!("kaon daemon: started for {build} (pid {}, port {}, {edges} edges).", info.pid, info.port);
            }
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("kaon daemon did not respond within 2s for {build}"))
}

/// CLI entrypoint: `kaon daemon [start|stop|status|--foreground] [-C BUILD_FOLDER]`.
pub fn daemon_cmd(args: &[String]) -> Result<u8, String> {
    let mut build = absolute(".");
    let mut action = "status";
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = crate::value_of(args, &mut i, "-C")? {
            build = absolute(&v);
        } else {
            match args[i].as_str() {
                "start" => action = "start",
                "stop" => action = "stop",
                "status" => action = "status",
                "--foreground" => action = "foreground",
                other => return Err(format!("unknown daemon option `{other}` (expected start|stop|status)")),
            }
        }
        i += 1;
    }

    match action {
        "foreground" => serve_foreground(&build),
        "start" => start_background(&build),
        "stop" => {
            let Some(info) = DaemonInfo::read(&build) else {
                if crate::is_agent_mode() {
                    println!("{}", json!({"ok": true, "running": false}));
                } else {
                    println!("kaon daemon: not running for {build}.");
                }
                return Ok(0);
            };
            let _ = rpc(&info, json!({"op": "stop"}));
            DaemonInfo::remove(&build);
            if crate::is_agent_mode() {
                println!("{}", json!({"ok": true, "stopped": true, "pid": info.pid as i64}));
            } else {
                println!("kaon daemon: stopped (pid {}).", info.pid);
            }
            Ok(0)
        }
        _ => {
            let Some(info) = DaemonInfo::read(&build) else {
                if crate::is_agent_mode() {
                    println!("{}", json!({"ok": true, "running": false, "build": build}));
                } else {
                    println!("kaon daemon: not running for {build}.");
                }
                return Ok(0);
            };
            let Some(st) = rpc(&info, json!({"op": "status"})) else {
                DaemonInfo::remove(&build);
                if crate::is_agent_mode() {
                    println!("{}", json!({"ok": true, "running": false, "build": build}));
                } else {
                    println!("kaon daemon: stale state removed; not running for {build}.");
                }
                return Ok(0);
            };
            if crate::is_agent_mode() {
                println!("{st}");
            } else {
                let edges = st.get("edges").and_then(|v| v.as_i64()).unwrap_or(0);
                let hits = st.get("noop_hits").and_then(|v| v.as_i64()).unwrap_or(0);
                let builds = st.get("builds_served").and_then(|v| v.as_i64()).unwrap_or(0);
                let watching = st.get("watching").and_then(|v| v.as_bool()).unwrap_or(false);
                let uptime = st.get("uptime_s").and_then(|v| v.as_i64()).unwrap_or(0);
                println!(
                    "kaon daemon: running for {build} (pid {}, port {}, {edges} edges, watching={watching}, builds={builds}, O(1) no-op hits={hits}, uptime={uptime}s).",
                    info.pid, info.port
                );
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_info_roundtrip_and_generation_stamped_noop_protocol() {
        let dir = slashes(&std::env::temp_dir().join(format!("kaon-daemon-test-{}", std::process::id())).to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(join(&dir, "build.shuriken"), "rule cc\n  command = echo hi\n").unwrap();

        let info = DaemonInfo {
            port: 45123,
            pid: 9999,
            token: "0123456789abcdef".into(),
            src: dir.clone(),
            build: dir.clone(),
        };
        info.write(&dir).unwrap();
        assert_eq!(DaemonInfo::read(&dir), Some(info.clone()));

        // Exercise the state machine directly: begin_build -> end_build -> O(1) check hit -> fs event invalidates.
        let state = Arc::new(Mutex::new(DaemonState::new(dir.clone(), dir.clone())));
        state.lock().unwrap().watcher_ok = true;
        let shutdown = Arc::new(AtomicBool::new(false));
        let tok = info.token.as_str();

        // Initially not clean.
        let c0 = handle_request(&json!({"op": "check", "token": tok, "targets": []}), tok, &state, &shutdown);
        assert_eq!(c0.get("clean").and_then(|v| v.as_bool()), Some(false));

        // Begin + end build with matching generation marks targets clean.
        let b1 = handle_request(&json!({"op": "begin_build", "token": tok}), tok, &state, &shutdown);
        let g1 = b1.get("gen").and_then(|v| v.as_i64()).unwrap();
        let e1 = handle_request(
            &json!({"op": "end_build", "token": tok, "build_ok": true, "gen": g1, "targets": []}),
            tok,
            &state,
            &shutdown,
        );
        assert_eq!(e1.get("marked_clean").and_then(|v| v.as_bool()), Some(true));

        // Next check hits O(1) zero-stat fast path!
        let c1 = handle_request(&json!({"op": "check", "token": tok, "targets": []}), tok, &state, &shutdown);
        assert_eq!(c1.get("clean").and_then(|v| v.as_bool()), Some(true));

        // A source edit invalidates immediately.
        state.lock().unwrap().note_fs_events(&[join(&dir, "src/main.cpp")]);
        let c2 = handle_request(&json!({"op": "check", "token": tok, "targets": []}), tok, &state, &shutdown);
        assert_eq!(c2.get("clean").and_then(|v| v.as_bool()), Some(false));

        // Wrong token is rejected.
        let bad = handle_request(&json!({"op": "status", "token": "wrong"}), tok, &state, &shutdown);
        assert_eq!(bad.get("ok").and_then(|v| v.as_bool()), Some(false));

        DaemonInfo::remove(&dir);
        assert!(DaemonInfo::read(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
