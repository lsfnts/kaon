//! The Rust compiler: which target it builds for, and what it says about itself.

use crate::toolchain::{Cache, Compiler, without_lithify};
use crate::util::*;
use std::rc::Rc;

pub struct Rustc {
    /// With `--target` if the default isn't what the C compiler builds for.
    pub cmd: Vec<String>,
    /// Without `--target`, for procedural macros: they run in the compiler.
    pub host_cmd: Vec<String>,
    /// Target selection flags (`--target`, `<triple>` or `--target=<triple>`) omitted for proc-macros.
    pub target_args: Vec<String>,
    pub version: String,
    pub target: String,
    /// Where the target's standard library is. Programs with a shared one need it to run.
    pub lib_dir: String,
    pub sysroot: String,
    stamp: String,
    cache: Rc<Cache>,
}

impl Rustc {
    pub fn detect(given: Option<Vec<String>>, c: Option<&Compiler>, cross: bool, cache: &Rc<Cache>) -> Result<Self, String> {
        let env = std::env::var("RUSTC").ok().filter(|v| !v.trim().is_empty() && !cross);
        let env = env.map(|v| v.split_whitespace().map(str::to_string).collect());
        let given = given.or(env);
        let mut cmd = without_lithify(given.unwrap_or_else(|| vec!["rustc".into()]));
        if which(&cmd[0]).is_none() {
            return Err(format!("no Rust compiler found: {} isn't in PATH", cmd[0]));
        }
        // Not from the cache: rustup's `rustc` stays the same file when it leads to another version.
        let o = run_readonly(&[cmd[0].clone(), "-vV".into()], "", &[], None)?;
        if o.code != 0 {
            return Err(format!("{} doesn't work:\n{}", cmd[0], o.err));
        }
        let field = |k: &str| o.out.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").trim().to_string();
        let (version, host) = (field("release:"), field("host:"));
        let mut host_cmd = cmd.clone();
        let mut target_args = Vec::new();
        let mut target = host.clone();
        if let Some(i) = cmd.iter().position(|a| a == "--target" || a.starts_with("--target=")) {
            let end = (i + if cmd[i] == "--target" { 2 } else { 1 }).min(cmd.len());
            target = cmd[i].strip_prefix("--target=").or(cmd.get(i + 1).map(String::as_str)).unwrap_or("").into();
            target_args = cmd[i..end].to_vec();
            host_cmd.drain(i..end);
        } else if let Some(c) = c.filter(|c| c.host.windows() && c.defines.contains_key("__MINGW32__")) {
            // Code of Rust's usual target on Windows, for MSVC, can't be linked with that of MinGW compilers.
            let arch = match c.host.cpu_family.as_str() {
                "x86" => "i686",
                a => a,
            };
            let kinds = if c.id == "clang" { ["gnullvm", "gnu"] } else { ["gnu", "gnullvm"] };
            let names = kinds.map(|k| format!("{arch}-pc-windows-{k}"));
            if !names.contains(&host) {
                let found = names.iter().find(|t| {
                    let ask = [cmd[0].clone(), "--target".into(), t.to_string(), "--print".into(), "target-libdir".into()];
                    run_readonly(&ask, "", &[], None).is_ok_and(|o| o.code == 0 && is_dir(&slashes(o.out.trim())))
                });
                target = found.cloned().ok_or_else(|| {
                    format!(
                        "{} builds for MinGW, and Rust doesn't have its libraries for that. Get them with: rustup target add {}",
                        c.link_cmd[0], names[0]
                    )
                })?;
                target_args = vec!["--target".into(), target.clone()];
                cmd.extend(target_args.iter().cloned());
            }
        }
        let mut r = Rustc {
            stamp: format!("rustc {cmd:?} {}", o.out),
            cmd,
            host_cmd,
            target_args,
            version,
            target,
            lib_dir: String::new(),
            sysroot: String::new(),
            cache: cache.clone(),
        };
        // Not from the cache either: the same version can be somewhere else now.
        let ask = ["--print", "sysroot", "--print", "target-libdir"].map(String::from);
        let paths = run_readonly(&[r.cmd.as_slice(), &ask].concat(), "", &[], None)?;
        if paths.code != 0 {
            return Err(format!("{} doesn't say where its libraries are:\n{}", r.cmd[0], paths.err));
        }
        let mut lines = paths.out.lines().map(|l| slashes(l.trim()));
        r.sysroot = lines.next().unwrap_or_default();
        r.lib_dir = lines.next().unwrap_or_default();
        r.stamp.push_str(&r.sysroot);
        Ok(r)
    }

    pub fn msvc(&self) -> bool {
        self.target.ends_with("-msvc")
    }

    fn cached(&self, args: &[&str], input: &str) -> Result<Output, String> {
        let key = sha1(&format!("{} {args:?} {input:?}", self.stamp));
        if let Some(o) = self.cache.get(&key) {
            return Ok(o);
        }
        let cmd: Vec<String> = self.cmd.iter().cloned().chain(args.iter().map(|a| a.to_string())).collect();
        let o = run_readonly(&cmd, "", &[], Some(input))?;
        self.cache.put(&key, &o);
        Ok(o)
    }

    /// Whether code compiles with these arguments.
    pub fn check(&self, code: &str, crate_type: &str, args: &[String], tmp: &str) -> Result<bool, String> {
        mkdir(tmp)?;
        let out = format!("{tmp}/rust-check.out");
        let link = format!("link={out}");
        let mut all = vec!["--crate-name", "check", "--crate-type", crate_type, "--emit", &link, "-Dunknown_lints"];
        all.extend(args.iter().map(String::as_str));
        all.push("-");
        let ok = self.cached(&all, code)?.code == 0;
        let _ = std::fs::remove_file(&out);
        Ok(ok)
    }

    /// What has to be linked with a Rust library that a program in another language uses.
    pub fn native_libs(&self, tmp: &str) -> Result<Vec<String>, String> {
        mkdir(tmp)?;
        let out = format!("{tmp}/rust-libs.a");
        let link = format!("link={out}");
        let args =
            ["--crate-name", "probe", "--crate-type", "staticlib", "--emit", &link, "--print", "native-static-libs", "-"];
        let o = self.cached(&args, "pub extern \"C\" fn probe() {}\n")?;
        let _ = std::fs::remove_file(&out);
        let text = o.out + &o.err;
        let Some(list) = text.lines().find_map(|l| l.split_once("native-static-libs:")) else {
            return Err(format!("rustc doesn't say which libraries its own need:\n{text}"));
        };
        // Compilers add the C library themselves.
        Ok(list.1.split_whitespace().filter(|l| *l != "-lc" && *l != "-lgcc_s").map(String::from).collect())
    }
}

/// The name of a crate: only letters, digits and `_`. What follows a `+` tells apart targets of the same crate.
pub fn crate_name(target: &str) -> String {
    target.split('+').next().unwrap().replace(['-', ' ', '.'], "_")
}
