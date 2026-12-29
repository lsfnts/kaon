//! The functions of the language, the methods of compilers, and the modules `fs`, `python` and `windows`.

use crate::interp::*;
use crate::options::*;
use crate::rustc::Rustc;
use crate::toolchain::*;
use crate::util::*;
use crate::value::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

fn lang(name: &str) -> R<&'static str> {
    match LANGS.iter().chain(&["rust"]).find(|l| **l == name) {
        Some(l) => Ok(l),
        None => bail!("Kaon doesn't support the language `{name}`, only {} and rust", LANGS.join(", ")),
    }
}

fn paths_inside(p: &str) -> bool {
    p.contains('/') || p.contains('\\')
}

impl Interp {
    pub fn call(&mut self, name: &str, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let flat: Vec<Value> = args.iter().flat_map(Value::flatten).collect();
        let strs = |what: &str| flat.iter().map(|v| str_of(v, what)).collect::<R<Vec<String>>>();
        let text = |vals: &[Value]| vals.iter().map(|v| v.display(false)).collect::<Vec<_>>().join(" ");
        let v = match name {
            "project" => return self.project(flat, kw),
            "add_languages" => {
                let native = kw.take("native");
                let (required, look) = kw.required(true)?;
                // Kaon has no compilers for the build machine.
                let only_native = matches!(native, Some(Value::Bool(true)));
                let mut ok = look;
                if look && !only_native {
                    for l in strs("add_languages()")? {
                        match self.add_language(&l) {
                            Ok(()) => {}
                            Err(e) if required => return Err(e),
                            Err(_) => ok = false,
                        }
                    }
                }
                Value::Bool(ok)
            }
            "add_project_arguments"
            | "add_project_link_arguments"
            | "add_global_arguments"
            | "add_global_link_arguments" => {
                let list = strs(name)?;
                let native = kw.bool("native", false)?;
                // Meson says so too: the arguments would have no effect on what came before.
                let own = |t: &AnyTarget| matches!(t, AnyTarget::Build(t) if t.subproject == self.subproject);
                if self.targets.iter().any(own) {
                    bail!("{name}() has to come before the first target");
                }
                for l in kw.strs("language")? {
                    let l = lang(&l)?;
                    let project = (self.subproject.clone(), l, native);
                    let to = match name {
                        "add_project_arguments" => self.project_args.entry(project).or_default(),
                        "add_project_link_arguments" => self.project_link_args.entry(project).or_default(),
                        "add_global_arguments" => self.global_args.entry((l, native)).or_default(),
                        _ => self.global_link_args.entry((l, native)).or_default(),
                    };
                    to.extend(list.iter().cloned());
                }
                Value::Void
            }
            "add_project_dependencies" => {
                let native = kw.bool("native", false)?;
                let own = |t: &AnyTarget| matches!(t, AnyTarget::Build(t) if t.subproject == self.subproject);
                if self.targets.iter().any(own) {
                    bail!("add_project_dependencies() has to come before the first target");
                }
                let deps = dep_list(flat)?;
                for l in kw.strs("language")? {
                    let l = lang(&l)?;
                    self.project_deps.entry((self.subproject.clone(), l, native)).or_default().extend(deps.iter().cloned());
                }
                Value::Void
            }
            "assert" => {
                arity(name, &args, 1, 2)?;
                match args[0] {
                    Value::Bool(true) => Value::Void,
                    Value::Bool(false) => bail!("assert failed: {}", text(&args[1..])),
                    _ => bail!("assert() needs a boolean"),
                }
            }
            "error" => bail!("{}", text(&args)),
            "warning" => {
                self.warn(text(&args));
                Value::Void
            }
            "message" => {
                self.log(format!("Message: {}", text(&args)));
                Value::Void
            }
            "debug" => {
                if self.verbose {
                    self.log(text(&args));
                }
                Value::Void
            }
            "disabler" => Value::Disabler,
            "is_disabler" => Value::Bool(matches!(args.first(), Some(Value::Disabler))),
            "is_variable" => {
                let n = strs(name)?;
                arity(name, &args, 1, 1)?;
                Value::Bool(self.lookup(&n[0]).is_ok())
            }
            "get_variable" => {
                arity(name, &args, 1, 2)?;
                if let Value::Disabler = args[0] {
                    return Ok(Value::Disabler);
                }
                let n = str_of(&args[0], "get_variable(): the name")?;
                match (self.lookup(&n), args.get(1)) {
                    (Err(_), Some(d)) => d.clone(),
                    (r, _) => r?,
                }
            }
            "set_variable" => {
                arity(name, &args, 2, 2)?;
                self.vars.insert(str_of(&args[0], "set_variable(): the name")?, args[1].clone());
                Value::Void
            }
            "unset_variable" => {
                for n in strs(name)? {
                    if self.vars.remove(&n).is_none() {
                        bail!("unknown variable `{n}`");
                    }
                }
                Value::Void
            }
            "get_option" => {
                arity(name, &args, 1, 1)?;
                self.get_option(&strs(name)?[0])?
            }
            "import" => {
                let (_, _) = kw.required(true)?;
                match strs(name)?.first().map(String::as_str) {
                    Some("fs") => Value::Module("fs"),
                    Some("pkgconfig") => Value::Module("pkgconfig"),
                    Some("python") => Value::Module("python"),
                    Some("windows") => Value::Module("windows"),
                    Some("rust" | "unstable-rust") => Value::Module("rust"),
                    Some(m) => bail!("Kaon doesn't have the module `{m}`, only fs, pkgconfig, python, rust and windows"),
                    None => bail!("import() needs a name"),
                }
            }
            "files" => {
                let list = flat.iter().map(|v| self.source_file(v)).collect::<R<Vec<_>>>()?;
                Value::Array(Rc::new(list.into_iter().map(|f| Value::File(Rc::new(f))).collect()))
            }
            "include_directories" => {
                let system = kw.bool("is_system", false)?;
                let dirs = strs(name)?.iter().map(|d| slashes(d)).collect::<Vec<_>>();
                for d in &dirs {
                    let rel = join(&self.subdir, d);
                    if !is_dir(&join(&self.src, &rel)) && !is_dir(&join(&self.build, &rel)) {
                        bail!("include_directories(): there is no folder `{d}`");
                    }
                }
                Value::Include(Rc::new(IncludeDirs { curdir: self.subdir.clone(), dirs, system }))
            }
            "join_paths" => strs(name)?.iter().fold(String::new(), |a, b| join_text(&a, b)).into(),
            "range" => {
                let n = |i: usize| match args.get(i) {
                    Some(Value::Int(n)) => Some(*n),
                    _ => None,
                };
                let (from, to, step) = match (n(0), n(1)) {
                    (Some(a), Some(b)) => (a, b, n(2).unwrap_or(1)),
                    (Some(a), None) => (0, a, 1),
                    _ => bail!("range() needs numbers"),
                };
                if step < 1 {
                    bail!("range() needs a positive step");
                }
                Value::Array(Rc::new((from..to).step_by(step as usize).map(Value::Int).collect()))
            }
            "environment" => {
                let mut e = EnvVars::default();
                if let Some(v) = args.first() {
                    e = self.env_of(v)?;
                }
                Value::Env(Rc::new(RefCell::new(e)))
            }
            "configuration_data" => {
                let mut c = ConfData::default();
                if let Some(Value::Dict(d)) = args.first() {
                    for (k, v) in d.iter() {
                        c.values.insert(k.to_string(), (v.clone(), String::new()));
                    }
                }
                Value::Conf(Rc::new(RefCell::new(c)))
            }
            "configure_file" => self.configure_file(&mut kw)?,
            "run_command" => {
                let check = kw.bool("check", false)?;
                kw.ignore(&["capture"]);
                let mut env = match kw.take("env") {
                    Some(v) => self.env_of(&v)?.resolve(),
                    None => vec![],
                };
                env.extend(self.script_env());
                let cmd = self.command_line(&args)?;
                let cwd = join(&self.src, &self.subdir);
                let o = run(&cmd, &cwd, &env, None)?;
                if check && o.code != 0 {
                    let shown = cmd.join(" ");
                    let shown: String = shown.chars().take(200).collect();
                    bail!("run_command() failed with exit code {}: {shown}\n{}{}", o.code, o.out, o.err);
                }
                Value::RunResult(Rc::new(o))
            }
            "find_program" => {
                let (required, look) = kw.required(true)?;
                let dirs = kw.strs("dirs")?;
                let versions = kw.strs("version")?;
                let disabler = kw.bool("disabler", false)?;
                let version_arg = kw.str("version_argument")?.unwrap_or_else(|| "--version".into());
                kw.ignore(&["native", "default_options"]);
                let names = flat.clone();
                let mut found = None;
                let mut shown = Vec::new();
                for n in names.iter().filter(|_| look) {
                    let p = match n {
                        Value::Str(s) => {
                            shown.push(s.to_string());
                            if let Some(v) = self.program_overrides.get(&**s) {
                                kw.end()?;
                                return Ok(v.clone());
                            }
                            self.find_program(s, &dirs)?
                        }
                        Value::File(f) => {
                            let path = self.full_path(f);
                            shown.push(path.clone());
                            self.find_program(&path, &[])?
                        }
                        v => bail!("find_program() can't look for {}", v.type_name()),
                    };
                    if p.cmd.is_empty() {
                        continue;
                    }
                    if !versions.is_empty() {
                        let have = self.program_version(&p, &version_arg)?;
                        if !versions.iter().all(|c| version_ok(&have, c)) {
                            continue;
                        }
                    }
                    found = Some(p);
                    break;
                }
                let shown = shown.join(" ");
                match found {
                    Some(p) => {
                        self.log(format!("Program {shown} found: {} ({})", crate::paint("YES", 32), p.cmd.join(" ")));
                        Value::Program(p)
                    }
                    None if required => bail!("the program `{shown}` wasn't found"),
                    None if disabler => Value::Disabler,
                    None => {
                        self.log(format!("Program {shown} found: {}", crate::paint("NO", 31)));
                        Value::Program(Rc::new(Program { name: shown, cmd: vec![] }))
                    }
                }
            }
            "dependency" => self.dependency(strs(name)?, &mut kw)?,
            "declare_dependency" => {
                let mut d = Dep { name: "internal".into(), found: true, internal: true, ..Dep::default() };
                d.include_dirs = self.include_list(kw.list("include_directories"))?;
                d.compile_args = kw.strs("compile_args")?;
                d.link_args = kw.strs("link_args")?;
                // A library that a custom target makes is linked like one among the sources.
                let (custom, libs): (Vec<_>, Vec<_>) = kw
                    .list("link_with")
                    .into_iter()
                    .partition(|v| matches!(v, Value::Custom(_) | Value::CustomIndex(..)));
                d.sources = custom;
                d.link_with = target_list(libs, "link_with")?;
                d.link_whole = target_list(kw.list("link_whole"), "link_whole")?;
                d.sources.extend(kw.list("objects"));
                for v in kw.list("sources") {
                    d.sources.push(match v {
                        Value::Str(_) => Value::File(Rc::new(self.source_file(&v)?)),
                        v => v,
                    });
                }
                d.deps = dep_list(kw.list("dependencies"))?;
                d.version = kw.str("version")?.unwrap_or_else(|| self.project_version.clone());
                match kw.take("variables") {
                    Some(Value::Dict(v)) => {
                        d.variables = v.iter().map(|(k, v)| (k.to_string(), v.display(false))).collect();
                    }
                    Some(v) => {
                        for v in v.flatten() {
                            let s = str_of(&v, "declare_dependency(): `variables`")?;
                            let Some((k, v)) = s.split_once('=') else { bail!("`{s}` is not name=value") };
                            d.variables.push((k.trim().into(), v.trim().into()));
                        }
                    }
                    None => {}
                }
                kw.ignore(&["extra_files"]);
                Value::Dep(Rc::new(d))
            }
            "executable" => return self.build_target(Kind::Executable, flat, kw),
            "static_library" => return self.build_target(Kind::Static, flat, kw),
            "shared_library" => return self.build_target(Kind::Shared, flat, kw),
            "shared_module" => return self.build_target(Kind::Module, flat, kw),
            "both_libraries" => return self.both_libraries(flat, kw),
            "library" => {
                if self.opts.text("default_library") == "both" {
                    return self.both_libraries(flat, kw);
                }
                let k = if self.opts.text("default_library") == "static" { Kind::Static } else { Kind::Shared };
                return self.build_target(k, flat, kw);
            }
            "build_target" => {
                let k = match kw.str("target_type")?.as_deref() {
                    Some("executable") => Kind::Executable,
                    Some("static_library") => Kind::Static,
                    Some("shared_library") => Kind::Shared,
                    Some("shared_module") => Kind::Module,
                    Some("both_libraries") => return self.both_libraries(flat, kw),
                    t => bail!("build_target(): Kaon doesn't support the type {t:?}"),
                };
                return self.build_target(k, flat, kw);
            }
            "custom_target" => {
                let c = self.custom_target(flat, &mut kw)?;
                Value::Custom(c)
            }
            "run_target" | "alias_target" => {
                let mut names = flat.clone();
                if names.is_empty() {
                    bail!("{name}() needs a name");
                }
                let mut target = str_of(&names.remove(0), name)?;
                if !self.subproject.is_empty() {
                    target = format!("{}@@{target}", self.subproject);
                }
                let command = kw.take("command").map(|c| self.target_command(&c)).transpose()?.unwrap_or_default();
                let mut depends = kw.list("depends");
                depends.extend(names);
                let env = kw.take("env").map(|e| self.env_of(&e)).transpose()?.map(|e| e.resolve());
                let c = Rc::new(Custom {
                    name: target.clone(),
                    subdir: self.subdir.clone(),
                    inputs: vec![],
                    outputs: vec![target],
                    command,
                    depfile: None,
                    depend_files: vec![],
                    depends,
                    depend_env: vec![],
                    always_stale: true,
                    build_by_default: false,
                    capture: false,
                    feed: false,
                    console: true,
                    env: env.unwrap_or_default(),
                    description: String::new(),
                    run_only: true,
                });
                self.targets.push(AnyTarget::Custom(c.clone()));
                Value::Custom(c)
            }
            "subdir" => {
                arity(name, &args, 1, 1)?;
                let d = slashes(&strs(name)?[0]);
                if kw.list("if_found").iter().any(|a| matches!(a, Value::Dep(d) if !d.found)) {
                    return Ok(Value::Void);
                }
                if is_abs(&d) || d.is_empty() {
                    bail!("subdir() needs a folder in the project");
                }
                let old = std::mem::take(&mut self.subdir);
                self.subdir = join(&old, &d);
                if build_file(&join(&self.src, &self.subdir)).is_none() {
                    bail!("the folder `{}` has no kaon.build or meson.build", self.subdir);
                }
                mkdir(&join(&self.build, &self.subdir))?;
                self.run_file()?;
                self.subdir = old;
                Value::Void
            }
            "subproject" => self.subproject(&strs(name)?, &mut kw)?,
            "summary" => {
                let section = kw.str("section")?.unwrap_or_default();
                let bool_yn = kw.bool("bool_yn", false)?;
                let sep = kw.str("list_sep")?;
                let show = |v: &Value| match v {
                    Value::Bool(b) if bool_yn => if *b { "YES" } else { "NO" }.to_string(),
                    v => v.display(false),
                };
                let line = |v: &Value| match v {
                    Value::Array(a) => {
                        let items: Vec<String> = a.iter().map(show).collect();
                        items.join(sep.as_deref().unwrap_or("\n"))
                    }
                    v => show(v),
                };
                let rows: Vec<(String, String)> = match args.as_slice() {
                    [Value::Dict(d)] => d.iter().map(|(k, v)| (k.to_string(), line(v))).collect(),
                    [Value::Str(k), v] => vec![(k.to_string(), line(v))],
                    _ => bail!("summary() needs a dictionary, or a name and a value"),
                };
                match self.summary.iter_mut().find(|(s, _)| *s == section) {
                    Some((_, r)) => r.extend(rows),
                    None => self.summary.push((section, rows)),
                }
                Value::Void
            }
            "test" | "benchmark" => {
                if flat.len() < 2 {
                    bail!("{name}() needs a name and a program");
                }
                let mut cmd = vec![match self.program_of(&flat[1])? {
                    Some(p) => Value::Program(p),
                    None => flat[1].clone(),
                }];
                cmd.extend(kw.list("args"));
                self.add_test(str_of(&flat[0], &format!("{name}(): the name"))?, cmd, name == "benchmark", &mut kw)?;
                Value::Void
            }
            "add_test_setup" => {
                arity(name, &args, 1, 1)?;
                let setup_name = str_of(&args[0], "add_test_setup(): the name")?;
                let env = kw.take("env").map(|e| self.env_of(&e)).transpose()?.map(|e| e.resolve()).unwrap_or_default();
                let exe_wrapper = kw.strs("exe_wrapper")?;
                let timeout_multiplier = match kw.take("timeout_multiplier") {
                    None => None,
                    Some(Value::Int(i)) => Some(i as f64),
                    Some(v) => bail!("add_test_setup(): `timeout_multiplier` must be a number, not {}", v.type_name()),
                };
                let exclude_suites = kw.strs("exclude_suites")?;
                let is_default = kw.bool("is_default", false)?;
                kw.ignore(&["gdb", "gdb_path"]);
                if is_default {
                    for s in &mut self.test_setups {
                        s.is_default = false;
                    }
                }
                self.test_setups.retain(|s| s.name != setup_name);
                self.test_setups.push(TestSetup {
                    name: setup_name,
                    env,
                    exe_wrapper,
                    timeout_multiplier,
                    exclude_suites,
                    is_default,
                });
                Value::Void
            }
            "generator" => {
                arity(name, &args, 1, 1)?;
                let exe = match self.program_of(&args[0])? {
                    Some(p) => Value::Program(p),
                    None => args[0].clone(),
                };
                let outputs = kw.strs("output")?;
                if outputs.is_empty() {
                    bail!("generator() needs `output`");
                }
                let arguments = kw.strs("arguments")?;
                let depfile = kw.str("depfile")?;
                let capture = kw.bool("capture", false)?;
                let depends = kw.list("depends");
                Value::Generator(Rc::new(Generator { exe, outputs, arguments, depfile, capture, depends }))
            }
            "install_data" | "install_headers" | "install_man" | "install_subdir" | "install_symlink"
            | "install_emptydir" => {
                self.warn_install();
                return Ok(Value::Void);
            }
            "vcs_tag" | "jar" | "structured_sources" => bail!("Kaon doesn't support {name}() yet"),
            _ => bail!("unknown function `{name}`"),
        };
        kw.end()?;
        Ok(v)
    }

    /// Variables for scripts that run while configuring or testing. They have Meson's names, as scripts expect these.
    pub fn script_env(&self) -> Vec<(String, String)> {
        vec![
            ("MESON_SOURCE_ROOT".into(), self.src.clone()),
            ("MESON_BUILD_ROOT".into(), self.build.clone()),
            ("MESON_PROJECT_SOURCE_ROOT".into(), join(&self.src, &self.project_dir)),
            ("MESON_PROJECT_BUILD_ROOT".into(), join(&self.build, &self.project_dir)),
            ("MESON_SUBDIR".into(), self.subdir.clone()),
        ]
    }

    pub fn env_of(&self, v: &Value) -> R<EnvVars> {
        let mut e = EnvVars::default();
        let mut set = |k: String, v: String| e.ops.push((k, "set", vec![v], String::new()));
        match v {
            Value::Env(e) => return Ok(e.borrow().clone()),
            Value::Dict(d) => {
                for (k, v) in d.iter() {
                    set(k.to_string(), v.flatten().iter().map(|v| v.display(false)).collect::<Vec<_>>().join(";"));
                }
            }
            v => {
                for s in v.flatten() {
                    let s = str_of(&s, "an environment variable")?;
                    let Some((k, v)) = s.split_once('=') else { bail!("`{s}` is not NAME=value") };
                    set(k.to_string(), v.to_string());
                }
            }
        }
        Ok(e)
    }

    /// The file that a string or file value stands for, which has to exist.
    pub fn source_file(&mut self, v: &Value) -> R<File> {
        let f = match v {
            Value::File(f) => return Ok((**f).clone()),
            Value::Str(s) => {
                let s = slashes(s);
                // Absolute names in the project become relative ones.
                match relative(&s, &self.src).filter(|r| is_abs(&s) && !r.starts_with("..")) {
                    Some(r) => File { built: false, path: r },
                    None => File { built: false, path: join(&self.subdir, &s) },
                }
            }
            v => bail!("expected a file, not {}", v.type_name()),
        };
        let path = self.full_path(&f);
        if !is_file(&path) {
            bail!("the file `{}` doesn't exist", f.path);
        }
        Ok(f)
    }

    fn include_list(&self, v: Vec<Value>) -> R<Vec<Rc<IncludeDirs>>> {
        v.into_iter()
            .map(|v| match v {
                Value::Include(i) => Ok(i),
                Value::Str(s) => {
                    Ok(Rc::new(IncludeDirs { curdir: self.subdir.clone(), dirs: vec![s.to_string()], system: false }))
                }
                v => bail!("expected include directories, not {}", v.type_name()),
            })
            .collect()
    }

    fn log_compiler(&self, c: &Compiler, note: &str) {
        let cmd = crate::paint(&c.cmd.join(" "), 1);
        self.log(format!("{} compiler{note}: {cmd} ({} {}, linker {})", lang_name(c.lang), c.id, c.version, c.linker_id));
    }

    /// In a cross build, finds compilers for programs that run while building. Only when there is one, as many cross
    /// builds do without.
    pub(crate) fn find_native_compilers(&mut self) -> R<()> {
        let langs: Vec<&'static str> = self.compilers.keys().copied().collect();
        let platform_stdlib = self.opts.text("b_stdlib") == "platform";
        for l in langs {
            if !self.native_compilers.contains_key(l) {
                let given = self.native_binaries.get(l).cloned();
                let c = Compiler::detect(l, given, &self.build_machine, Purpose::ForBuild, &self.cache, platform_stdlib)
                    .map_err(|e| format!("programs with `native: true` need a compiler for this machine: {e}"))?;
                self.log_compiler(&c, " for this machine");
                self.native_compilers.insert(l, Rc::new(c));
            }
        }
        Ok(())
    }

    pub fn add_language(&mut self, name: &str) -> R<()> {
        let l = lang(name)?;
        if self.compilers.contains_key(l) || l == "rust" && self.rust.is_some() {
            return Ok(());
        }
        if l == "rust" {
            let c = self.compilers.values().next().cloned();
            let given = self.binaries.get("rust").cloned();
            let r = Rustc::detect(given, c.as_deref(), self.cross, &self.cache)?;
            if !self.opts.text("b_target").is_empty() && !is_dir(&r.lib_dir) {
                bail!("Rust doesn't have its libraries for {0}. Get them with: rustup target add {0}", r.target);
            }
            self.log(format!("Rust compiler: {} ({}, target {})", crate::paint(&r.cmd[0], 1), r.version, r.target));
            self.rust = Some(Rc::new(r));
            return Ok(());
        }
        let given = self.binaries.get(l).cloned();
        let purpose = if self.cross { Purpose::Cross } else { Purpose::Native };
        let platform_stdlib = self.opts.text("b_stdlib") == "platform";
        let c = Compiler::detect(l, given, &self.machine, purpose, &self.cache, platform_stdlib)?;
        crate::xclang::check_sanitizers(&c, &self.opts.list("b_sanitize"))?;
        if self.opts.text("b_pgo") != "off" && c.id != "clang" {
            bail!("b_pgo needs Clang, not {}", c.link_cmd[0]);
        }
        let has_msan = self.opts.list("b_sanitize").iter().any(|s| s.split(',').any(|x| x.trim() == "memory"));
        if has_msan {
            let target = crate::runtimes::target_of(&c);
            if !c.xclang() || !target.contains("linux") || target.contains("musl") {
                bail!("b_sanitize=memory is only supported for xclang Linux targets with glibc, not `{target}`");
            }
            if self.opts.text("b_stdlib") == "platform" {
                bail!("b_sanitize=memory builds libc++ from source and can't be used with b_stdlib=platform");
            }
        }
        if self.opts.text("b_runtimes") == "source" {
            if self.opts.text("b_stdlib") == "platform" {
                bail!("b_runtimes=source can't be used with b_stdlib=platform");
            }
            if !c.xclang() {
                bail!("b_runtimes=source needs xclang, not {}", c.link_cmd[0]);
            }
            if c.msvc() {
                bail!("b_runtimes=source isn't supported for Microsoft's ABI");
            }
        }
        self.log_compiler(&c, "");
        if self.compilers.is_empty() && !self.cross {
            // What the compiler builds for matters, not the machine it runs on: it may be a 32-bit one.
            let mut m = (*self.machine).clone();
            let family = [
                ("__x86_64__", "x86_64"),
                ("__i386__", "x86"),
                ("__aarch64__", "aarch64"),
                ("__arm__", "arm"),
                ("__riscv", if c.defines.get("__riscv_xlen").is_some_and(|x| x == "32") { "riscv32" } else { "riscv64" }),
            ];
            if let Some((_, f)) = family.iter().find(|(d, _)| c.defines.contains_key(*d)) {
                m.cpu_family = f.to_string();
                if self.machine.cpu_family != *f {
                    m.cpu = f.to_string();
                }
            }
            self.machine = Rc::new(m);
        }
        let first = self.compilers.is_empty();
        self.compilers.insert(l, Rc::new(c));
        if first && self.rust.take().is_some() {
            // Which target Rust builds for depends on this compiler.
            self.add_language("rust")?;
        }
        Ok(())
    }

    fn project(&mut self, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let mut names = args.iter().map(|v| str_of(v, "project()")).collect::<R<Vec<_>>>()?;
        if names.is_empty() {
            bail!("project() needs a name");
        }
        let name = names.remove(0);
        if let Some(need) = kw.str("meson_version")?
            && !need.split(',').all(|c| version_ok(MESON_VERSION, c))
        {
            bail!("the project needs Meson {need}, and Kaon has the language of Meson {MESON_VERSION}");
        }
        if let Some(need) = kw.str("kaon_version")?
            && !need.split(',').all(|c| version_ok(env!("CARGO_PKG_VERSION"), c))
        {
            bail!("the project needs Kaon {need}, and this is {}", env!("CARGO_PKG_VERSION"));
        }
        let version = match kw.take("version") {
            None => "undefined".to_string(),
            Some(Value::Str(s)) => s.to_string(),
            Some(v) => match v.flatten().first() {
                Some(Value::File(f)) => {
                    let path = self.full_path(f);
                    self.regen.push(path.clone());
                    read(&path)?.trim().to_string()
                }
                _ => bail!("project(): `version` must be a string or a file"),
            },
        };
        let license = kw.strs("license")?;
        kw.ignore(&["license_files"]);
        if let Some(d) = kw.str("subproject_dir")?
            && self.subproject.is_empty()
        {
            self.subproject_dir = d;
        }
        let defaults = default_options(kw.take("default_options"))?;
        kw.end()?;
        self.project_name = name.clone();
        self.project_version = version.clone();
        self.project_license = license;

        let dir = join(&self.src, &self.project_dir);
        if let Some(opt_name) = options_file(&dir) {
            let opts_path = join(&dir, opt_name);
            self.regen.push(opts_path.clone());
            self.read_options(&opts_path)?;
        }
        if self.subproject.is_empty() {
            // Those for subprojects apply when they are read.
            for (k, v) in defaults.iter().filter(|(k, _)| k.contains(':')) {
                self.opts.given.entry(k.clone()).or_insert_with(|| v.clone());
            }
            self.opts.defaults.extend(defaults);
            let (defaults, given) = (self.opts.defaults.clone(), self.opts.given.clone());
            self.opts.set_all(&defaults, |n| !n.contains(':'))?;
            let known = self.opts.all.clone();
            // Options of languages and subprojects may only become known later.
            if let Some(n) = given.keys().find(|n| !known.contains_key(*n) && !n.contains(':')) {
                bail!("unknown option `{n}`");
            }
            self.opts.set_all(&given, |n| known.contains_key(n))?;
        } else {
            let sub = self.subproject.clone();
            let given = self.opts.given.clone();
            let given = given.iter().filter_map(|(k, v)| Some((k.strip_prefix(&format!("{sub}:"))?.to_string(), v.clone())));
            for (k, v) in defaults.into_iter().chain(given) {
                // A built-in option gets its own value for the subproject. A build type is only one for all of it.
                let own = format!("{sub}:{k}");
                if !self.opts.all.contains_key(&own) && k != "buildtype" {
                    match self.opts.all.get(&k).filter(|o| !o.project) {
                        Some(o) => {
                            let o = o.clone();
                            self.opts.all.insert(own.clone(), o);
                        }
                        None => bail!("the subproject `{sub}` has no option `{k}`"),
                    }
                }
                if self.opts.all.contains_key(&own) {
                    self.opts.set(&own, &v)?;
                }
            }
        }
        self.log(format!("Project: {} {version}", crate::paint(&name, 1)));
        names.sort_by_key(|n| n == "rust");
        for l in names {
            self.add_language(&l)?;
        }
        if self.subproject.is_empty() {
            let m = &self.machine;
            self.log(format!("Host machine: {} {}", m.system, m.cpu_family));
        }
        Ok(Value::Void)
    }

    /// Reads `kaon.options` or `meson.options`, which only have calls of `option()`.
    fn read_options(&mut self, path: &str) -> R<()> {
        use crate::parse::{ExprKind, Stmt, parse};
        let shown = join(&self.project_dir, basename(path));
        let at = |msg: String, line: u32| Error { msg, at: Some((shown.clone(), line)) };
        for s in parse(&read(path)?).map_err(|e| at(e.msg, e.line))? {
            let Stmt::Expr(e) = &s else {
                return Err(at("an options file can only have calls of option()".into(), 0));
            };
            let ExprKind::Call(f, args) = &e.kind else {
                return Err(at("an options file can only have calls of option()".into(), e.line));
            };
            if f != "option" || args.pos.len() != 1 {
                return Err(at("an options file can only have calls of option(), with a name".into(), e.line));
            }
            let mut r = || -> R<()> {
                let name = str_of(&self.eval(&args.pos[0])?, "option(): the name")?;
                let mut get = BTreeMap::new();
                for (k, v) in &args.kw {
                    get.insert(k.as_str(), self.eval(v)?);
                }
                let choices: Option<Vec<String>> = get
                    .get("choices")
                    .map(|c| c.flatten().iter().map(|v| str_of(v, "option(): a choice")).collect())
                    .transpose()?;
                let int = |k: &str| match get.get(k) {
                    Some(Value::Int(i)) => Some(*i),
                    _ => None,
                };
                let ty = get.get("type").map(|t| str_of(t, "option(): `type`")).transpose()?.unwrap_or_default();
                let (kind, default) = match ty.as_str() {
                    "string" => (OptKind::Str, String::new()),
                    "boolean" => (OptKind::Bool, "true".into()),
                    "combo" => {
                        let c = choices.unwrap_or_default();
                        let first = c.first().cloned().unwrap_or_default();
                        (OptKind::Combo(c), first)
                    }
                    "integer" => (OptKind::Int(int("min"), int("max")), String::new()),
                    "array" => {
                        let d = choices.clone().unwrap_or_default().join(",");
                        (OptKind::Array(choices), d)
                    }
                    "feature" => (OptKind::Feature, "auto".into()),
                    t => bail!("option(): unknown type `{t}`"),
                };
                let mut opt = Opt {
                    kind,
                    value: OptValue::Str(String::new()),
                    description: get.get("description").map(|d| d.display(false)).unwrap_or_default(),
                    project: true,
                    yields: matches!(get.get("yield"), Some(Value::Bool(true))),
                };
                opt.value = opt.parse(&name, &get.get("value").map_or(default, option_text))?;
                let own = if self.subproject.is_empty() { name } else { format!("{}:{name}", self.subproject) };
                self.opts.all.insert(own, opt);
                Ok(())
            };
            r().map_err(|err| if err.at.is_none() { at(err.msg, e.line) } else { err })?;
        }
        Ok(())
    }

    fn subproject(&mut self, args: &[String], kw: &mut Kw) -> R<Value> {
        let (required, look) = kw.required(true)?;
        kw.ignore(&["version"]);
        let defaults = default_options(kw.take("default_options"))?;
        let Some(name) = args.first() else { bail!("subproject() needs a name") };
        let found = if look { self.enter_subproject(name, &defaults)? } else { None };
        match found {
            Some(s) => Ok(Value::Subproject(s)),
            None if required => {
                bail!("the subproject `{name}` isn't in {}. Kaon doesn't download subprojects", self.subproject_dir)
            }
            None => Ok(Value::Subproject(Rc::new(Subproject { found: false, vars: Default::default() }))),
        }
    }

    /// Reads a subproject, or takes it from an earlier call. `None` if its folder isn't there.
    fn enter_subproject(&mut self, name: &str, defaults: &[(String, String)]) -> R<Option<Rc<Subproject>>> {
        if let Some(s) = self.subprojects.get(name) {
            return Ok(s.clone());
        }
        let dir = format!("{}/{name}", self.subproject_dir);
        if build_file(&format!("{}/{dir}", self.src)).is_none() {
            return Ok(None);
        }
        self.log(format!("\nSubproject {}", crate::paint(name, 1)));
        // What the command line says about it counts more.
        for (k, v) in defaults {
            self.opts.given.entry(format!("{name}:{k}")).or_insert_with(|| v.clone());
        }
        let project = (self.project_name.clone(), self.project_version.clone(), self.project_license.clone());
        let vars = std::mem::take(&mut self.vars);
        let subdir = std::mem::replace(&mut self.subdir, dir.clone());
        let project_dir = std::mem::replace(&mut self.project_dir, dir.clone());
        let old_name = std::mem::replace(&mut self.subproject, name.to_string());
        mkdir(&join(&self.build, &dir))?;
        self.run_file()?;
        let sub = Rc::new(Subproject { found: true, vars: std::mem::replace(&mut self.vars, vars) });
        self.subdir = subdir;
        self.project_dir = project_dir;
        self.subproject = old_name;
        (self.project_name, self.project_version, self.project_license) = project;
        self.log(format!("Subproject {name} finished\n"));
        self.subprojects.insert(name.to_string(), Some(sub.clone()));
        Ok(Some(sub))
    }

    fn configure_file(&mut self, kw: &mut Kw) -> R<Value> {
        let Some(mut output) = kw.str("output")? else { bail!("configure_file() needs an `output`") };
        let input = kw.list("input").iter().map(|v| self.source_file(v)).collect::<R<Vec<_>>>()?;
        if let Some(i) = input.first() {
            output = output.replace("@BASENAME@", stem(&i.path)).replace("@PLAINNAME@", basename(&i.path));
        }
        if paths_inside(&output) {
            bail!("configure_file(): `output` can't have a folder");
        }
        let c_format = kw.str("output_format")?.is_none_or(|f| f == "c");
        let macro_name = kw.str("macro_name")?;
        let format = kw.str("format")?.unwrap_or_else(|| "meson".into());
        let copy = kw.bool("copy", false)?;
        let command = kw.take("command");
        let capture = kw.bool("capture", false)?;
        kw.ignore(&["encoding"]);
        let conf = match kw.take("configuration") {
            Some(Value::Conf(c)) => Some(c.borrow().clone()),
            Some(Value::Dict(d)) => Some(ConfData {
                values: d.iter().map(|(k, v)| (k.to_string(), (v.clone(), String::new()))).collect(),
            }),
            Some(v) => bail!("configure_file(): `configuration` can't be {}", v.type_name()),
            None => None,
        };
        let file = File { built: true, path: join(&self.subdir, &output) };
        let out = self.full_path(&file);
        for i in &input {
            let p = self.full_path(i);
            self.regen.push(p);
        }
        match (conf, command, input.first()) {
            (Some(conf), None, None) => {
                write_if_changed(&out, &config_header(&conf, c_format, macro_name.as_deref())?)?;
            }
            (Some(conf), None, Some(i)) => {
                if format != "meson" {
                    bail!("configure_file(): Kaon only supports the format `meson`, not `{format}`");
                }
                let text = read(&self.full_path(i))?;
                let (text, missing) = substitute(&text, &conf)?;
                if !missing.is_empty() {
                    self.warn(format!("{} uses variables that aren't set: {}", i.path, missing.join(", ")));
                }
                write_if_changed(&out, &text)?;
            }
            (None, None, Some(i)) if copy => {
                let from = self.full_path(i);
                let new = std::fs::read(&from).map_err(|e| format!("can't read {from}: {e}"))?;
                if !std::fs::read(&out).is_ok_and(|old| old == new) {
                    std::fs::write(&out, new).map_err(|e| format!("can't write {out}: {e}"))?;
                    forget_listings();
                }
            }
            (None, Some(command), _) => {
                let cmd = self.command_line(&[command])?;
                let ins: Vec<String> = input.iter().map(|i| self.full_path(i)).collect();
                let cmd: Vec<String> = cmd
                    .into_iter()
                    .map(|a| {
                        a.replace("@INPUT@", &ins.join(" "))
                            .replace("@OUTPUT@", &out)
                            .replace("@OUTDIR@", &join(&self.build, &self.subdir))
                    })
                    .collect();
                let o = run(&cmd, &join(&self.src, &self.subdir), &self.script_env(), None)?;
                if o.code != 0 {
                    bail!("configure_file(): the command failed with exit code {}\n{}{}", o.code, o.out, o.err);
                }
                if capture {
                    write_if_changed(&out, &o.out)?;
                }
            }
            _ => bail!("configure_file() needs exactly one of `configuration`, `command` and `copy`"),
        }
        Ok(Value::File(Rc::new(file)))
    }

    fn dependency(&mut self, names: Vec<String>, kw: &mut Kw) -> R<Value> {
        let (required, look) = kw.required(true)?;
        let versions = kw.strs("version")?;
        let static_only = kw.bool("static", false)?;
        let disabler = kw.bool("disabler", false)?;
        let not_found = kw.str("not_found_message")?;
        let fallback = kw.strs("fallback")?;
        kw.ignore(&["native", "allow_fallback", "default_options", "method", "modules", "language", "include_type"]);
        for name in names.iter().filter(|_| look) {
            if let Some(v) = self.dep_overrides.get(name) {
                return Ok(v.clone());
            }
            // The same dependency has to be the same value, as a target only gets each one once.
            let key = format!("{name} {static_only}");
            if let Some(d) = self.dep_cache.get(&key).filter(|d| versions.iter().all(|c| version_ok(&d.version, c))) {
                return Ok(Value::Dep(d.clone()));
            }
            let Some(mut d) = self.find_dependency(name, static_only)? else { continue };
            if !versions.iter().all(|c| version_ok(&d.version, c)) {
                self.log(format!("Dependency {name} found: {} (version {})", crate::paint("NO", 31), d.version));
                continue;
            }
            d.name = name.clone();
            d.found = true;
            self.log(format!("Dependency {name} found: {} {}", crate::paint("YES", 32), d.version));
            let d = Rc::new(d);
            self.dep_cache.insert(key, d.clone());
            return Ok(Value::Dep(d));
        }
        let shown = names.join(", ");
        if let Some(sub) = fallback.first().filter(|_| look)
            && let Some(s) = self.enter_subproject(sub, &[])?
        {
            // The subproject says which of its dependencies this is, by a variable or with override_dependency().
            let dep = fallback.get(1).and_then(|v| s.vars.get(v));
            let dep = dep.or_else(|| names.iter().find_map(|n| self.dep_overrides.get(n)));
            if let Some(Value::Dep(d)) = dep
                && d.found
                && versions.iter().all(|c| version_ok(&d.version, c))
            {
                return Ok(Value::Dep(d.clone()));
            }
        }
        if required {
            bail!("the dependency `{shown}` wasn't found. {}", not_found.unwrap_or_default());
        }
        self.log(format!("Dependency {shown} found: {}", crate::paint("NO", 31)));
        if disabler {
            return Ok(Value::Disabler);
        }
        Ok(Value::Dep(Rc::new(Dep { name: shown, ..Dep::default() })))
    }

    fn find_dependency(&mut self, name: &str, static_only: bool) -> R<Option<Dep>> {
        if name == "threads" {
            let args = if self.machine.darwin() { vec![] } else { vec!["-pthread".to_string()] };
            let link = args.clone();
            return Ok(Some(Dep { compile_args: args, link_args: link, version: "unknown".into(), ..Dep::default() }));
        }
        let pkg = self.binaries.get("pkg-config").cloned().or_else(|| {
            let p = std::env::var("PKG_CONFIG").ok().unwrap_or_else(|| "pkg-config".into());
            // The build machine's packages are of no use for another one.
            let usable = !self.cross || std::env::var("PKG_CONFIG_LIBDIR").is_ok();
            which(&p).filter(|_| usable).map(|p| vec![p])
        });
        if let Some(pkg) = pkg {
            let ask = |args: &[&str]| -> R<Option<String>> {
                let cmd: Vec<String> = pkg.iter().cloned().chain(args.iter().map(|a| a.to_string())).collect();
                let o = run(&cmd, "", &[], None)?;
                Ok((o.code == 0).then(|| o.out.trim().to_string()))
            };
            if let Some(version) = ask(&["--modversion", name])? {
                let split = |s: Option<String>| -> Vec<String> {
                    s.unwrap_or_default().split_whitespace().map(str::to_string).collect()
                };
                let mut libs = vec!["--libs", name];
                if static_only {
                    libs.insert(0, "--static");
                }
                return Ok(Some(Dep {
                    version,
                    compile_args: split(ask(&["--cflags", name])?),
                    link_args: split(ask(&libs)?),
                    ..Dep::default()
                }));
            }
        }
        if name == "vulkan"
            && let Ok(sdk) = std::env::var("VULKAN_SDK")
        {
            let sdk = normalize(&slashes(&sdk));
            let (lib, inc, lib_dir) =
                if self.machine.windows() { ("vulkan-1", "Include", "Lib") } else { ("vulkan", "include", "lib") };
            let (inc, lib_dir) = (join(&sdk, inc), join(&sdk, lib_dir));
            if is_file(&join(&inc, "vulkan/vulkan.h")) && is_dir(&lib_dir) {
                // The version is in the header.
                let core = read(&join(&inc, "vulkan/vulkan_core.h")).unwrap_or_default();
                let num = |key: &str| {
                    let l = core.lines().find(|l| l.starts_with(key))?;
                    let digits = l[key.len()..].chars().skip_while(|c| !c.is_ascii_digit());
                    Some(digits.take_while(char::is_ascii_digit).collect::<String>())
                };
                let full = core.lines().find(|l| l.starts_with("#define VK_HEADER_VERSION_COMPLETE"));
                let minor = full.and_then(|l| l.split(',').nth(2)).map(|s| s.trim().to_string()).unwrap_or_default();
                let patch = num("#define VK_HEADER_VERSION ").unwrap_or_default();
                return Ok(Some(Dep {
                    version: format!("1.{minor}.{patch}"),
                    compile_args: vec![format!("-I{inc}")],
                    link_args: vec![format!("-L{lib_dir}"), format!("-l{lib}")],
                    ..Dep::default()
                }));
            }
        }
        Ok(None)
    }

    pub fn target_command(&mut self, v: &Value) -> R<Vec<Value>> {
        let mut cmd = v.flatten();
        if let Some(first) = cmd.first().cloned()
            && let Some(p) = self.program_of(&first)?
        {
            cmd[0] = Value::Program(p);
        }
        if let Some(Value::Program(p)) = cmd.iter().find(|v| matches!(v, Value::Program(p) if p.cmd.is_empty())) {
            bail!("the program `{}` wasn't found", p.name);
        }
        Ok(cmd)
    }

    fn custom_target(&mut self, args: Vec<Value>, kw: &mut Kw) -> R<Rc<Custom>> {
        let what = "custom_target()";
        let name = args.first().map(|v| str_of(v, what)).transpose()?;
        let mut inputs = Vec::new();
        for v in kw.list("input") {
            inputs.push(match v {
                Value::Str(_) => Value::File(Rc::new(self.source_file(&v)?)),
                v => v,
            });
        }
        let command = kw.take("command").map(|c| self.target_command(&c)).transpose()?.unwrap_or_default();
        if command.is_empty() {
            bail!("{what} needs a `command`");
        }
        let first = match inputs.first() {
            Some(Value::File(f)) => f.path.clone(),
            Some(Value::Custom(c)) => c.outputs[0].clone(),
            Some(Value::CustomIndex(c, i)) => c.outputs[*i].clone(),
            _ => String::new(),
        };
        let names = |s: String| {
            if first.is_empty() {
                return s;
            }
            s.replace("@BASENAME@", stem(&first)).replace("@PLAINNAME@", basename(&first))
        };
        let outputs: Vec<String> = kw.strs("output")?.into_iter().map(names).collect();
        if outputs.is_empty() {
            bail!("{what} needs an `output`");
        }
        if let Some(o) = outputs.iter().find(|o| paths_inside(o) || o.contains('@')) {
            bail!("{what}: `{o}` can't be the name of an output");
        }
        let depfile = kw.str("depfile")?.map(names).map(|d| d.replace("@OUTPUT@", &outputs[0]));
        let mut depend_files = Vec::new();
        for f in kw.list("depend_files") {
            depend_files.push(self.source_file(&f)?);
        }
        let depend_env = kw.strs("depend_env")?;
        if let Some(n) = depend_env.iter().find(|n| n.is_empty() || n.contains([' ', '=', '$', ';'])) {
            bail!("{what}: `{n}` isn't the name of an environment variable");
        }
        let env = kw.take("env").map(|e| self.env_of(&e)).transpose()?.map(|e| e.resolve());
        let install = self.no_install(kw)?;
        let c = Rc::new(Custom {
            name: name.unwrap_or_else(|| outputs[0].clone()),
            subdir: self.subdir.clone(),
            inputs,
            outputs,
            command,
            depfile,
            depend_files,
            depends: kw.list("depends"),
            depend_env,
            always_stale: kw.bool("build_always_stale", false)?,
            // What would be installed is built.
            build_by_default: kw.bool("build_by_default", install)?,
            capture: kw.bool("capture", false)?,
            feed: kw.bool("feed", false)?,
            console: kw.bool("console", false)?,
            env: env.unwrap_or_default(),
            description: String::new(),
            run_only: false,
        });
        self.targets.push(AnyTarget::Custom(c.clone()));
        Ok(c)
    }

    /// Installing isn't supported, which doesn't change what is built. Returns whether it's asked for.
    fn no_install(&mut self, kw: &mut Kw) -> R<bool> {
        let install = kw.bool("install", false)?;
        kw.ignore(&["install_dir", "install_mode", "install_tag", "install_rpath", "install_vala_targets"]);
        if install {
            self.warn_install();
        }
        Ok(install)
    }

    pub fn warn_install(&mut self) {
        if !std::mem::replace(&mut self.warned_install, true) {
            self.warn("Kaon doesn't install. The project is built, but what it says about installing has no effect");
        }
    }

    fn build_target(&mut self, kind: Kind, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let Some(name) = args.first().map(|v| str_of(v, "the name of a target")).transpose()? else {
            bail!("{} needs a name", kw.what);
        };
        if paths_inside(&name) {
            bail!("the name of a target can't have a folder: `{name}`");
        }
        let text = |v: Option<Value>| match v {
            Some(Value::Str(s)) => Some(s.to_string()),
            _ => None,
        };
        let (prefix, suffix) = (text(kw.take("name_prefix")), text(kw.take("name_suffix")));

        let mut t = Target {
            name,
            kind,
            subdir: self.subdir.clone(),
            filename: String::new(),
            subproject: self.subproject.clone(),
            sources: vec![],
            generated: vec![],
            generated_lists: vec![],
            objects: vec![],
            extracted: vec![],
            include_dirs: self.include_list(kw.list("include_directories"))?,
            embed_dirs: self.include_list(kw.list("embed_directories"))?,
            implicit_include: kw.bool("implicit_include_directories", true)?,
            args: BTreeMap::new(),
            pch: BTreeMap::new(),
            link_args: kw.strs("link_args")?,
            link_with: vec![],
            link_whole: vec![],
            link_depends: vec![],
            deps: vec![],
            overrides: vec![],
            win_subsystem: kw.str("win_subsystem")?.unwrap_or_else(|| "console".into()),
            build_by_default: kw.bool("build_by_default", true)?,
            pic: None,
            pie: None,
            native: kw.bool("native", false)?,
            rust: None,
        };
        t.args.insert("rust", kw.strs("rust_args")?);
        for l in LANGS {
            t.args.insert(l, kw.strs(&format!("{l}_args"))?);
            let pch = kw.strs(&format!("{l}_pch"))?;
            if let Some(h) = pch.first() {
                let path = join(&self.subdir, h);
                if !is_file(&join(&self.src, &path)) {
                    bail!("the precompiled header `{h}` doesn't exist");
                }
                t.pch.insert(l, path);
            }
        }
        if let Some(Value::Bool(b)) = kw.take("pic") {
            t.pic = Some(b);
        }
        if let Some(Value::Bool(b)) = kw.take("pie") {
            t.pie = Some(b);
        }
        match kw.take("override_options") {
            Some(Value::Dict(d)) => t.overrides = d.iter().map(|(k, v)| (k.to_string(), option_text(v))).collect(),
            Some(v) => {
                for v in v.flatten() {
                    let s = str_of(&v, "`override_options`")?;
                    let Some((k, v)) = s.split_once('=') else { bail!("`{s}` is not option=value") };
                    t.overrides.push((k.to_string(), v.to_string()));
                }
            }
            None => {}
        }
        for (k, v) in &t.overrides {
            match self.opts.all.get(k) {
                Some(o) => drop(o.parse(k, v)?),
                None => bail!("`override_options` has the unknown option `{k}`"),
            }
        }
        for v in kw.list("link_depends") {
            t.link_depends.push(match v {
                Value::Str(_) => Value::File(Rc::new(self.source_file(&v)?)),
                v => v,
            });
        }
        kw.ignore(&["extra_files", "d_import_dirs", "gnu_symbol_visibility", "dependencies_first"]);
        self.no_install(&mut kw)?;

        let mut sources: Vec<Value> = args[1..].to_vec();
        sources.extend(kw.list("sources"));
        for v in &sources {
            self.add_source(&mut t, v)?;
        }
        for v in kw.list("objects") {
            match v {
                Value::Str(_) | Value::File(_) => t.objects.push(self.source_file(&v)?),
                v @ Value::Objects(..) => self.add_source(&mut t, &v)?,
                v => bail!("`objects` can't have {}", v.type_name()),
            }
        }
        // Libraries named here come before those of dependencies.
        for v in kw.list("link_with") {
            match v {
                Value::Target(l) if l.kind != Kind::Executable => t.link_with.push(l),
                Value::BothLibs(b) => t.link_with.push(b.shared.clone()),
                v @ (Value::Custom(_) | Value::CustomIndex(..)) => self.add_source(&mut t, &v)?,
                v => bail!("`link_with` can't have {}", v.type_name()),
            }
        }
        t.link_whole.extend(target_list(kw.list("link_whole"), "link_whole")?);
        let deps = dep_list(kw.list("dependencies"))?;
        let (abi, crate_type) = (kw.str("rust_abi")?, kw.str("rust_crate_type")?);
        let names = match kw.take("rust_dependency_map") {
            Some(Value::Dict(d)) => d.iter().map(|(k, v)| (k.to_string(), v.display(false))).collect(),
            Some(v) => bail!("`rust_dependency_map` must be a dictionary, not {}", v.type_name()),
            None => vec![],
        };
        kw.end()?;
        let mut seen = Vec::new();
        self.add_deps(&mut t, &deps, &mut seen)?;
        // Apply add_project_dependencies() for every language used by this target (or all declared project langs).
        let mut proj_deps: Vec<Rc<Dep>> = Vec::new();
        let mut target_langs: Vec<&'static str> = t.sources.iter().filter_map(|f| lang_of(&f.path)).collect();
        if target_langs.is_empty() {
            target_langs.extend(LANGS.iter().copied());
            target_langs.push("rust");
        }
        for l in target_langs {
            if let Some(list) = self.project_deps.get(&(t.subproject.clone(), l, t.native)) {
                proj_deps.extend(list.iter().cloned());
            }
        }
        if !proj_deps.is_empty() {
            self.add_deps(&mut t, &proj_deps, &mut seen)?;
        }

        let mut files = t.sources.iter().map(|f| f.path.as_str()).chain(
            t.generated.iter().flat_map(|(c, n)| {
                c.outputs.iter().enumerate().filter(|(i, _)| n.is_none_or(|n| n == *i)).map(|(_, o)| o.as_str())
            }),
        );
        if files.any(|f| lang_of(f) == Some("rust")) {
            let default = match (kind, abi.as_deref()) {
                (_, Some(a)) if a != "c" && a != "rust" => bail!("`rust_abi` must be c or rust, not `{a}`"),
                (Kind::Executable, _) => "bin",
                (Kind::Static, Some("c")) => "staticlib",
                (Kind::Static, _) => "rlib",
                (_, Some("c")) => "cdylib",
                _ => "dylib",
            };
            let crate_type = match (kind, crate_type.as_deref()) {
                (_, None) => default,
                (Kind::Executable, Some("bin")) => "bin",
                (Kind::Static, Some("lib" | "rlib")) => "rlib",
                (Kind::Static, Some("staticlib")) => "staticlib",
                (Kind::Shared, Some("lib" | "dylib")) => "dylib",
                (Kind::Shared, Some("cdylib")) => "cdylib",
                (Kind::Shared, Some("proc-macro")) => "proc-macro",
                (_, Some(c)) => bail!("{}: this can't be a Rust crate of the type `{c}`", t.name),
            };
            t.rust = Some(RustCrate { crate_type: crate_type.into(), names });
        }
        if t.native && self.cross && t.rust.as_ref().is_none_or(|r| r.crate_type != "proc-macro") {
            if kind != Kind::Executable || t.rust.is_some() || !t.link_with.is_empty() || !t.link_whole.is_empty() {
                bail!("{}: in a cross build, only C and C++ programs without libraries can be `native: true`", t.name);
            }
            self.find_native_compilers()?;
        }
        self.target_file(&mut t, prefix, suffix);
        Ok(Value::Target(self.add_target(t)?))
    }

    /// Names the file that a target makes.
    fn target_file(&self, t: &mut Target, prefix: Option<String>, suffix: Option<String>) {
        let m = self.machine_of(t);
        let win = m.windows();
        let rust = t.rust.as_ref().map(|r| r.crate_type.as_str());
        let default_prefix = match t.kind {
            Kind::Executable => "",
            // As rustc names them.
            Kind::Shared if win && rust.is_some() => "",
            Kind::Shared | Kind::Module if m.system == "cygwin" => "cyg",
            _ => "lib",
        };
        let default_suffix = match t.kind {
            Kind::Executable if win => "exe",
            Kind::Executable => "",
            Kind::Static if rust == Some("rlib") => "rlib",
            Kind::Static => "a",
            _ if win => "dll",
            Kind::Shared if m.darwin() => "dylib",
            _ => "so",
        };
        let prefix = prefix.unwrap_or_else(|| default_prefix.into());
        let suffix = suffix.unwrap_or_else(|| default_suffix.into());
        // rustc looks for crates that others use by the names of their files.
        let name = if t.rust_abi() { t.name.replace(['-', ' ', '.'], "_") } else { t.name.clone() };
        t.filename = format!("{prefix}{name}{}{suffix}", if suffix.is_empty() { "" } else { "." });
    }

    fn add_target(&mut self, t: Target) -> R<Rc<Target>> {
        if t.rust.is_none() {
            if let Some(l) = t.link_with.iter().chain(&t.link_whole).find(|l| l.rust_abi()) {
                bail!("only Rust can use the library `{}`. For `{}` to use it, it needs rust_abi: 'c'", l.name, t.name);
            }
            if let Some(l) = t.link_whole.iter().find(|l| l.rust.is_some() && t.kind == Kind::Static) {
                bail!("the Rust library `{}` can't be put into another library. Use link_with", l.name);
            }
        } else if t.rust.as_ref().is_some_and(|r| r.crate_type == "proc-macro")
            && let Some(r) = self.rust.as_ref().filter(|r| !r.target_args.is_empty())
            && let Some(l) = t.link_with.iter().chain(&t.link_whole).find(|l| {
                l.rust.as_ref().is_none_or(|r| r.crate_type != "proc-macro")
            })
        {
            bail!(
                "the procedural macro `{}` can't use `{}`: that is built for {}, but the macro runs in the compiler",
                t.name,
                l.name,
                r.target
            );
        }
        // A static library has the objects of those it's linked with as a whole, as archives can't contain archives.
        let empty = t.sources.is_empty()
            && t.generated.is_empty()
            && t.generated_lists.is_empty()
            && t.objects.is_empty()
            && t.extracted.is_empty();
        if empty && t.link_whole.is_empty() {
            self.warn(format!("the target `{}` has no sources", t.name));
        }
        let out = t.output();
        let clash = self.targets.iter().any(|o| match o {
            AnyTarget::Build(o) => o.output() == out,
            AnyTarget::Custom(c) => !c.run_only && (0..c.outputs.len()).any(|i| c.output(i) == out),
        });
        if clash {
            bail!("two targets make `{out}`");
        }
        let t = Rc::new(t);
        self.targets.push(AnyTarget::Build(t.clone()));
        Ok(t)
    }

    /// `rust.test()`: a program with the tests in the source of a library.
    fn rust_test(&mut self, args: &[Value], kw: &mut Kw) -> R<Value> {
        let [name, Value::Target(lib)] = args else { bail!("rust.test() needs a name and a Rust target") };
        let name = str_of(name, "rust.test(): the name")?;
        if lib.rust.is_none() {
            bail!("rust.test(): `{}` isn't a Rust target", lib.name);
        }
        let mut t = Target {
            name: name.clone(),
            kind: Kind::Executable,
            subdir: self.subdir.clone(),
            filename: String::new(),
            subproject: lib.subproject.clone(),
            sources: lib.sources.clone(),
            generated: lib.generated.clone(),
            generated_lists: lib.generated_lists.clone(),
            objects: lib.objects.clone(),
            extracted: lib.extracted.clone(),
            include_dirs: vec![],
            embed_dirs: vec![],
            implicit_include: false,
            args: lib.args.clone(),
            pch: BTreeMap::new(),
            link_args: lib.link_args.clone(),
            link_with: lib.link_with.clone(),
            link_whole: lib.link_whole.clone(),
            link_depends: vec![],
            deps: lib.deps.clone(),
            overrides: lib.overrides.clone(),
            win_subsystem: "console".into(),
            build_by_default: false,
            pic: None,
            pie: None,
            native: lib.native,
            rust: Some(RustCrate { crate_type: "bin".into(), names: lib.rust.as_ref().unwrap().names.clone() }),
        };
        let rust_args = t.args.entry("rust").or_default();
        rust_args.push("--test".into());
        rust_args.extend(kw.strs("rust_args")?);
        t.link_with.extend(target_list(kw.list("link_with"), "link_with")?);
        t.link_whole.extend(target_list(kw.list("link_whole"), "link_whole")?);
        let deps = dep_list(kw.list("dependencies"))?;
        self.add_deps(&mut t, &deps, &mut Vec::new())?;
        self.target_file(&mut t, None, None);
        let exe = self.add_target(t)?;
        let mut cmd = vec![Value::Target(exe)];
        cmd.extend(kw.list("args"));
        self.add_test(name, cmd, false, kw)?;
        Ok(Value::Void)
    }

    fn both_libraries(&mut self, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let prefix = kw.take("name_prefix");
        let suffix = kw.take("name_suffix");
        if let Some(ref p) = prefix {
            kw.set("name_prefix", p.clone());
        }
        if let Some(ref s) = suffix {
            kw.set("name_suffix", s.clone());
        }
        let text = |v: Option<Value>| match v {
            Some(Value::Str(s)) => Some(s.to_string()),
            _ => None,
        };
        let (prefix, suffix) = (text(prefix), text(suffix));
        let Value::Target(shared) = self.build_target(Kind::Shared, args, kw)? else {
            unreachable!()
        };
        let (sources, generated, generated_lists, objects, extracted, rust) = if let Some(rc) = &shared.rust {
            (
                shared.sources.clone(),
                shared.generated.clone(),
                shared.generated_lists.clone(),
                shared.objects.clone(),
                shared.extracted.clone(),
                Some(RustCrate { crate_type: "staticlib".into(), names: rc.names.clone() }),
            )
        } else {
            // Reuse the shared library's compiled objects for the static archive when possible (zero double-compilation!).
            (vec![], vec![], vec![], shared.objects.clone(), vec![(shared.clone(), true)], None)
        };
        let mut st = Target {
            name: shared.name.clone(),
            kind: Kind::Static,
            subdir: shared.subdir.clone(),
            filename: String::new(),
            subproject: shared.subproject.clone(),
            sources,
            generated,
            generated_lists,
            objects,
            extracted,
            include_dirs: shared.include_dirs.clone(),
            embed_dirs: shared.embed_dirs.clone(),
            implicit_include: shared.implicit_include,
            args: shared.args.clone(),
            pch: BTreeMap::new(),
            link_args: shared.link_args.clone(),
            link_with: shared.link_with.clone(),
            link_whole: shared.link_whole.clone(),
            link_depends: shared.link_depends.clone(),
            deps: shared.deps.clone(),
            overrides: shared.overrides.clone(),
            win_subsystem: shared.win_subsystem.clone(),
            build_by_default: shared.build_by_default,
            pic: Some(true),
            pie: shared.pie,
            native: shared.native,
            rust,
        };
        self.target_file(&mut st, prefix, suffix);
        let static_lib = self.add_target(st)?;
        Ok(Value::BothLibs(Rc::new(BothLibs { shared, static_lib })))
    }

    fn add_test(&mut self, name: String, cmd: Vec<Value>, is_benchmark: bool, kw: &mut Kw) -> R<()> {
        let mut suites = kw.strs("suite")?;
        if suites.is_empty() {
            suites.push(String::new());
        }
        let env = kw.take("env").map(|e| self.env_of(&e)).transpose()?.map(|e| e.resolve());
        self.tests.push(Test {
            name,
            suites,
            cmd,
            env: env.unwrap_or_default(),
            workdir: kw.str("workdir")?.unwrap_or_default(),
            timeout: kw.int("timeout", 30)?,
            should_fail: kw.bool("should_fail", false)?,
            parallel: if is_benchmark { false } else { kw.bool("is_parallel", true)? },
            priority: kw.int("priority", 0)?,
            depends: kw.list("depends"),
            is_benchmark,
        });
        if let Some(p) = kw.str("protocol")?
            // The programs of these test libraries say with their exit code whether all tests passed.
            && !matches!(p.as_str(), "exitcode" | "rust" | "gtest")
        {
            bail!("test(): Kaon only supports the protocol `exitcode`, not `{p}`");
        }
        kw.ignore(&["verbose"]);
        Ok(())
    }

    /// `compiler.run()`: compiles a program with `cmd` and runs it. Not from the cache, as it could do anything.
    fn run_check(&mut self, mut cmd: Vec<String>, suffix: &str, code: &str, kw: &mut Kw) -> R<Value> {
        let shown = kw.str("name")?;
        kw.ignore(&["dependencies", "include_directories", "no_builtin_args", "werror", "required"]);
        if self.cross && !self.binaries.contains_key("exe_wrapper") {
            bail!("run() can't run programs for another machine without an `exe_wrapper` in the cross file");
        }
        let tmp = join(&self.private, "check");
        mkdir(&tmp)?;
        let (src, exe) = (format!("{tmp}/run.{suffix}"), format!("{tmp}/run.exe"));
        std::fs::write(&src, code).map_err(|e| format!("can't write {src}: {e}"))?;
        cmd.extend([src, "-o".into(), exe.clone()]);
        let mut o = run(&cmd, &tmp, &[], None)?;
        if o.code != 0 {
            o.code = NOT_COMPILED;
        } else {
            let wrapper = self.binaries.get("exe_wrapper").cloned().unwrap_or_default();
            o = run(&wrapper.into_iter().chain([exe.clone()]).collect::<Vec<_>>(), &tmp, &[], None)?;
        }
        let _ = std::fs::remove_file(&exe);
        if let Some(n) = shown {
            let result = if o.code == NOT_COMPILED { "doesn't compile".into() } else { format!("exit code {}", o.code) };
            self.log(format!("Checking run \"{n}\": {result}"));
        }
        Ok(Value::RunResult(Rc::new(o)))
    }

    pub fn rustc_method(&mut self, r: &Rc<Rustc>, name: &str, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let what = kw.what.clone();
        let flat: Vec<Value> = args.iter().flat_map(Value::flatten).collect();
        let list = || flat.iter().map(|v| str_of(v, &what)).collect::<R<Vec<_>>>();
        let tmp = join(&self.private, "check");
        // Programs are linked by the compiler that also links them in the build, or what works here could fail there.
        let linker: Vec<String> = match self.compilers.get("c").or_else(|| self.compilers.values().next()) {
            Some(c) if !r.msvc() => {
                let rest = c.link_cmd[1..].iter().map(|a| format!("-Clink-arg={a}"));
                let linker = ["-Cdefault-linker-libraries".to_string(), format!("-Clinker={}", c.link_cmd[0])];
                linker.into_iter().chain(rest).chain(crate::xclang::rust_link_args(c, &r.target)).collect()
            }
            Some(c) => crate::xclang::rust_msvc_link_args(c),
            _ => vec![],
        };
        let v: Value = match name {
            "get_id" => "rustc".into(),
            "version" => r.version.as_str().into(),
            "cmd_array" => r.cmd.clone().into(),
            "get_argument_syntax" => if r.msvc() { "msvc" } else { "gcc" }.into(),
            "get_supported_arguments" | "has_argument" | "has_multi_arguments" | "first_supported_argument"
            | "get_supported_link_arguments" | "has_link_argument" | "has_multi_link_arguments"
            | "first_supported_link_argument" => {
                let list = list()?;
                let link = name.contains("link_");
                let check = |a: &[String]| {
                    let passed_on = a.iter().map(|a| if link { format!("-Clink-arg={a}") } else { a.clone() });
                    let all: Vec<String> = linker.iter().cloned().chain(passed_on).collect();
                    r.check("fn main() {}\n", "bin", &all, &tmp)
                };
                if name.starts_with("has_multi_") {
                    Value::Bool(check(&list)?)
                } else {
                    let mut good = Vec::new();
                    for a in list {
                        if check(std::slice::from_ref(&a))? {
                            good.push(a);
                        }
                    }
                    match name {
                        "has_argument" | "has_link_argument" => Value::Bool(!good.is_empty()),
                        "first_supported_argument" | "first_supported_link_argument" => {
                            good.into_iter().take(1).collect::<Vec<_>>().into()
                        }
                        _ => good.into(),
                    }
                }
            }
            "compiles" | "links" => {
                let Some(code) = list()?.into_iter().next() else { bail!("{what} needs code") };
                let mut extra = linker;
                extra.extend(kw.strs("args")?);
                let shown = kw.str("name")?.unwrap_or_default();
                let ok = r.check(&code, if name == "links" { "bin" } else { "rlib" }, &extra, &tmp)?;
                if !shown.is_empty() {
                    self.log(format!("Checking {name} \"{shown}\": {}", yes_no(ok)));
                }
                Value::Bool(ok)
            }
            "run" => {
                let Some(code) = list()?.into_iter().next() else { bail!("{what} needs code") };
                let mut cmd = r.cmd.clone();
                cmd.extend(["--crate-type", "bin", "-Dunknown_lints"].map(String::from));
                cmd.extend(linker);
                cmd.extend(kw.strs("args")?);
                return self.run_check(cmd, "rs", &code, &mut kw);
            }
            _ => bail!("Kaon doesn't support the method `{name}` of the Rust compiler"),
        };
        kw.end()?;
        Ok(v)
    }

    fn add_source(&mut self, t: &mut Target, v: &Value) -> R<()> {
        match v {
            Value::Str(_) | Value::File(_) => {
                let f = self.source_file(v)?;
                if is_object(&f.path) {
                    t.objects.push(f);
                } else if !t.sources.contains(&f) {
                    t.sources.push(f);
                }
            }
            Value::Objects(o, all) => t.extracted.push((o.clone(), *all)),
            Value::Custom(c) => t.generated.push((c.clone(), None)),
            Value::CustomIndex(c, i) => t.generated.push((c.clone(), Some(*i))),
            Value::GeneratedList(g) => t.generated_lists.push(g.clone()),
            v => bail!("the sources of `{}` can't have {}", t.name, v.type_name()),
        }
        Ok(())
    }

    fn add_deps(&mut self, t: &mut Target, deps: &[Rc<Dep>], seen: &mut Vec<*const Dep>) -> R<()> {
        for d in deps {
            if seen.contains(&Rc::as_ptr(d)) {
                continue;
            }
            seen.push(Rc::as_ptr(d));
            if !d.internal {
                if d.found {
                    t.deps.push(d.clone());
                }
                continue;
            }
            for s in &d.sources {
                self.add_source(t, s)?;
            }
            t.include_dirs.extend(d.include_dirs.iter().cloned());
            for l in &d.link_with {
                if !t.link_with.iter().any(|x| Rc::ptr_eq(x, l)) {
                    t.link_with.push(l.clone());
                }
            }
            for l in &d.link_whole {
                if !t.link_whole.iter().any(|x| Rc::ptr_eq(x, l)) {
                    t.link_whole.push(l.clone());
                }
            }
            if !d.compile_args.is_empty() || !d.link_args.is_empty() {
                t.deps.push(Rc::new(Dep {
                    found: true,
                    compile_args: d.compile_args.clone(),
                    link_args: d.link_args.clone(),
                    ..Dep::default()
                }));
            }
            self.add_deps(t, &d.deps, seen)?;
        }
        Ok(())
    }

    /// Include folders for a check, which runs in another folder than the build.
    fn check_includes(&self, v: Vec<Value>) -> R<Vec<String>> {
        let mut out = Vec::new();
        for i in self.include_list(v)? {
            for d in &i.dirs {
                let rel = join(&i.curdir, d);
                out.push(format!("-I{}", normalize(&join(&self.build, &rel))));
                out.push(format!("-I{}", normalize(&join(&self.src, &rel))));
            }
        }
        Ok(out)
    }

    pub fn compiler_method(&mut self, c: &Rc<Compiler>, name: &str, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let what = kw.what.clone();
        let flat: Vec<Value> = args.iter().flat_map(Value::flatten).collect();
        let tmp = join(&self.private, "check");
        let yes = |b: bool| if b { crate::paint("YES", 32) } else { crate::paint("NO", 31) };
        let strs = || flat.iter().map(|v| str_of(v, &what)).collect::<R<Vec<_>>>();
        // Options of the machine file, such as the target, apply to checks too.
        let base = |i: &Interp, link: bool| {
            let mut a = i.opts.list(&format!("{}_args", c.lang));
            if link {
                a.extend(i.opts.list(&format!("{}_link_args", c.lang)));
            }
            a
        };
        let v: Value = match name {
            "get_id" => c.id.into(),
            "get_linker_id" => c.linker_id.as_str().into(),
            "version" => c.version.as_str().into(),
            "cmd_array" => c.cmd.clone().into(),
            "get_argument_syntax" => "gcc".into(),
            "get_define" | "has_define" => {
                let prefix = kw.strs("prefix")?.join("\n");
                let mut extra = base(self, false);
                extra.extend(kw.strs("args")?);
                for d in dep_list(kw.list("dependencies"))? {
                    extra.extend(d.compile_args.iter().cloned());
                }
                extra.extend(self.check_includes(kw.list("include_directories"))?);
                let Some(key) = strs()?.first().cloned() else { bail!("{what} needs a name") };
                let value = c.macro_value(&key, &prefix, &extra)?;
                if name == "has_define" { Value::Bool(value.is_some()) } else { value.unwrap_or_default().into() }
            }
            "symbols_have_underscore_prefix" => Value::Bool(self.machine.darwin()),
            "get_supported_arguments"
            | "get_supported_link_arguments"
            | "has_argument"
            | "has_link_argument"
            | "has_multi_arguments"
            | "has_multi_link_arguments"
            | "first_supported_argument"
            | "first_supported_link_argument" => {
                let linking = name.contains("link");
                let (required, _) = kw.required(false)?;
                let checked = kw.str("checked")?;
                let list = strs()?;
                let base = base(self, linking);
                let sets: Vec<Vec<String>> = if name.contains("multi") {
                    vec![list.clone()]
                } else {
                    list.iter().map(|a| vec![a.clone()]).collect()
                };
                let full: Vec<Vec<String>> = sets.iter().map(|s| base.iter().chain(s).cloned().collect()).collect();
                let ok = if checked.as_deref() == Some("off") {
                    vec![true; sets.len()]
                } else {
                    c.supported(&full, linking, &tmp)?
                };
                let shown = |i: usize| sets[i].join(" ");
                let bad: Vec<_> = (0..ok.len()).filter(|i| !ok[*i]).map(shown).collect();
                let kind = if linking { "linker" } else { lang_name(c.lang) };
                if bad.is_empty() {
                    self.log(format!("{kind} supports {}: {}", list.join(" "), yes(true)));
                } else {
                    self.log(format!("{kind} doesn't support {}", bad.join(" ")));
                }
                if (required || checked.as_deref() == Some("require")) && !bad.is_empty() {
                    bail!("the {} compiler doesn't support {}", lang_name(c.lang), bad.join(" "));
                }
                let good = (0..ok.len()).filter(|i| ok[*i]).map(|i| sets[i][0].clone());
                match name {
                    "get_supported_arguments" | "get_supported_link_arguments" => good.collect::<Vec<_>>().into(),
                    "first_supported_argument" | "first_supported_link_argument" => {
                        good.take(1).collect::<Vec<_>>().into()
                    }
                    _ => Value::Bool(ok.first().copied().unwrap_or(true)),
                }
            }
            "compiles" | "links" | "has_header" | "check_header" | "has_header_symbol" | "has_function" | "has_type"
            | "has_member" | "has_members" | "sizeof" | "alignment" | "compute_int"
            | "has_function_attribute" | "get_supported_function_attributes" => {
                let (required, look) = kw.required(false)?;
                let shown = kw.str("name")?;
                let prefix = kw.strs("prefix")?.join("\n");
                let werror = kw.bool("werror", false)?;
                let low = kw.int("low", -1024)?;
                let high = kw.int("high", 1024)?;
                let guess = match kw.take("guess") {
                    Some(Value::Int(n)) => Some(n),
                    Some(_) => bail!("{what}: `guess` has to be a number"),
                    None => None,
                };
                let mut extra = base(self, name == "links" || name == "has_function");
                extra.extend(kw.strs("args")?);
                if werror {
                    extra.push("-Werror".into());
                }
                extra.extend(self.check_includes(kw.list("include_directories"))?);
                let mut link = Vec::new();
                for d in dep_list(kw.list("dependencies"))? {
                    let dirs = d.include_dirs.iter().cloned().map(Value::Include).collect();
                    extra.extend(self.check_includes(dirs)?);
                    extra.extend(d.compile_args.iter().cloned());
                    link.extend(d.link_args.iter().cloned());
                }
                kw.ignore(&["no_builtin_args"]);
                kw.end()?;
                if !look {
                    return Ok(Value::Bool(false));
                }
                let a = |i: usize| -> R<String> {
                    match flat.get(i) {
                        Some(Value::File(f)) => Ok(read(&self.full_path(f))?),
                        Some(v) => str_of(v, &what),
                        None => bail!("{what} takes more arguments"),
                    }
                };
                let (code, mode) = match name {
                    "compiles" => (a(0)?, Mode::Compile),
                    "links" => (a(0)?, Mode::Link),
                    "has_header" => {
                        let h = a(0)?;
                        let code = format!(
                            "{prefix}\n#ifdef __has_include\n#if !__has_include(\"{h}\")\n#error \"no header\"\n#endif\n\
                             #else\n#include <{h}>\n#endif\n"
                        );
                        (code, Mode::Preprocess)
                    }
                    "check_header" => (format!("{prefix}\n#include <{}>\n", a(0)?), Mode::Compile),
                    "has_header_symbol" => {
                        let (h, s) = (a(0)?, a(1)?);
                        let test = |s: &str| {
                            format!("{prefix}\n#include <{h}>\nint main(void) {{\n#ifndef {s}\n  {s};\n#endif\n  return 0;\n}}\n")
                        };
                        // C++ has names that aren't expressions, such as those of templates.
                        let using = format!("{prefix}\n#include <{h}>\nusing {s};\nint main(void) {{ return 0; }}\n");
                        if c.lang.ends_with("pp") && c.check(&using, Mode::Compile, &extra, &tmp)? {
                            (using, Mode::Compile)
                        } else {
                            (test(&s), Mode::Compile)
                        }
                    }
                    "has_function" => {
                        let f = a(0)?;
                        let extern_c = if c.lang.ends_with("pp") { "extern \"C\"\n" } else { "" };
                        // Declared as something else, so that a missing prefix doesn't matter.
                        let code = if prefix.contains("#include") {
                            format!("{prefix}\nint main(void) {{\n  void *a = (void*) &{f};\n  long long b = (long long) a;\n  return (int) b;\n}}\n")
                        } else {
                            format!(
                                "{prefix}\n#define {f} kaon_disabled_{f}\n#include <limits.h>\n#undef {f}\n{extern_c}char {f} (void);\n\
                                 int main(void) {{ return {f} (); }}\n"
                            )
                        };
                        (code, Mode::Link)
                    }
                    "has_type" => {
                        (format!("{prefix}\nvoid bar(void) {{ (void) sizeof({}); }}\n", a(0)?), Mode::Compile)
                    }
                    "has_member" | "has_members" => {
                        let t = a(0)?;
                        if flat.len() < 2 {
                            bail!("{what} takes at least a type and one member name");
                        }
                        let mut body = format!("{prefix}\nvoid bar(void) {{ {t} foo; ");
                        for idx in 1..flat.len() {
                            let m = a(idx)?;
                            body.push_str(&format!("(void)(foo.{m}); "));
                        }
                        body.push_str("(void)foo; }\n");
                        (body, Mode::Compile)
                    }
                    "has_function_attribute" => {
                        let attr = a(0)?;
                        let code = format!(
                            "#ifdef __has_attribute\n#if !__has_attribute({attr})\n#error \"no attr\"\n#endif\n#else\n#error \"no __has_attribute\"\n#endif\n"
                        );
                        (code, Mode::Preprocess)
                    }
                    "get_supported_function_attributes" => {
                        let attrs = strs()?;
                        let mut supported = Vec::new();
                        for attr in attrs {
                            let code = format!(
                                "#ifdef __has_attribute\n#if !__has_attribute({attr})\n#error \"no attr\"\n#endif\n#else\n#error \"no __has_attribute\"\n#endif\n"
                            );
                            if c.check(&code, Mode::Preprocess, &extra, &tmp)? {
                                supported.push(attr);
                            }
                        }
                        return Ok(supported.into());
                    }
                    "alignment" => {
                        let t = a(0)?;
                        // Verify type is valid first.
                        let valid = format!("{prefix}\n#include <stddef.h>\nint a[(__alignof__({t}) >= 1) ? 1 : -1];\n");
                        if !c.check(&valid, Mode::Compile, &extra, &tmp)? {
                            return Ok(Value::Int(-1));
                        }
                        // Alignments are powers of two: check 1, 2, 4, 8, ... up to 4096.
                        let mut n = 1i64;
                        while n <= 4096 {
                            let code = format!("{prefix}\n#include <stddef.h>\nint a[(__alignof__({t}) == {n}) ? 1 : -1];\n");
                            if c.check(&code, Mode::Compile, &extra, &tmp)? {
                                self.log(format!("Alignment of {t}: {n}"));
                                return Ok(Value::Int(n));
                            }
                            n <<= 1;
                        }
                        return Ok(Value::Int(-1));
                    }
                    "sizeof" => {
                        let t = a(0)?;
                        // O(log N) binary search with exponential upper-bound bracket.
                        let valid = format!("{prefix}\n#include <stddef.h>\nint a[(sizeof({t}) >= 0) ? 1 : -1];\n");
                        if !c.check(&valid, Mode::Compile, &extra, &tmp)? {
                            return Ok(Value::Int(-1));
                        }
                        let mut hi = 8i64;
                        while hi < (1 << 20) {
                            let code = format!("{prefix}\n#include <stddef.h>\nint a[(sizeof({t}) <= {hi}) ? 1 : -1];\n");
                            if c.check(&code, Mode::Compile, &extra, &tmp)? {
                                break;
                            }
                            hi <<= 2;
                        }
                        let mut lo = 0i64;
                        while lo < hi {
                            let mid = lo + (hi - lo) / 2;
                            let code = format!("{prefix}\n#include <stddef.h>\nint a[(sizeof({t}) > {mid}) ? 1 : -1];\n");
                            if c.check(&code, Mode::Compile, &extra, &tmp)? {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        self.log(format!("Size of {t}: {lo}"));
                        return Ok(Value::Int(lo));
                    }
                    "compute_int" => {
                        let expr = a(0)?;
                        if let Some(g) = guess {
                            let code = format!("{prefix}\n#include <stddef.h>\nint a[(({expr}) == ({g})) ? 1 : -1];\n");
                            if c.check(&code, Mode::Compile, &extra, &tmp)? {
                                self.log(format!("Computing int of `{expr}`: {g}"));
                                return Ok(Value::Int(g));
                            }
                        }
                        let mut lo = low;
                        let mut hi = high;
                        if lo > hi {
                            bail!("compute_int(): low ({lo}) > high ({hi})");
                        }
                        while lo < hi {
                            let mid = lo + (hi - lo) / 2;
                            let code = format!("{prefix}\n#include <stddef.h>\nint a[(({expr}) > ({mid})) ? 1 : -1];\n");
                            if c.check(&code, Mode::Compile, &extra, &tmp)? {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        let verify = format!("{prefix}\n#include <stddef.h>\nint a[(({expr}) == ({lo})) ? 1 : -1];\n");
                        if !c.check(&verify, Mode::Compile, &extra, &tmp)? {
                            bail!("compute_int(): could not determine value of `{expr}` in range [{low}, {high}]");
                        }
                        self.log(format!("Computing int of `{expr}`: {lo}"));
                        return Ok(Value::Int(lo));
                    }
                    _ => unreachable!(),
                };
                extra.extend(link);
                let mut ok = c.check(&code, mode, &extra, &tmp)?;
                if name == "has_function" && !ok {
                    // Some functions are only in the compiler, such as alloca().
                    let f = a(0)?;
                    let f = if f.starts_with("__builtin_") { f } else { format!("__builtin_{f}") };
                    let code = format!("#if !__has_builtin({f})\n#error \"no builtin\"\n#endif\n");
                    ok = c.check(&code, Mode::Compile, &extra, &tmp)?;
                }
                let shown = shown.unwrap_or_else(|| match name {
                    "compiles" | "links" => String::new(),
                    _ => flat.iter().map(|v| v.display(false)).collect::<Vec<_>>().join(" "),
                });
                if !shown.is_empty() {
                    self.log(format!("Checking {name} \"{shown}\": {}", yes(ok)));
                }
                if required && !ok {
                    bail!("the check {name} \"{shown}\" failed");
                }
                return Ok(Value::Bool(ok));
            }
            "run" => {
                let code = match flat.first() {
                    Some(Value::File(f)) => read(&self.full_path(f))?,
                    Some(v) => str_of(v, &what)?,
                    None => bail!("{what} needs code"),
                };
                let mut cmd = c.link_cmd.clone();
                cmd.extend(base(self, true));
                cmd.extend(kw.strs("args")?);
                let suffix = match c.lang {
                    "objc" => "m",
                    "objcpp" => "mm",
                    l => l,
                };
                return self.run_check(cmd, suffix, &code, &mut kw);
            }
            "find_library" => {
                let (required, look) = kw.required(true)?;
                let dirs = kw.strs("dirs")?;
                let static_only = kw.bool("static", false)?;
                let disabler = kw.bool("disabler", false)?;
                let headers = kw.strs("has_headers")?;
                kw.ignore(&["header_include_directories", "header_dependencies", "header_args", "header_prefix"]);
                let Some(lib) = strs()?.first().cloned() else { bail!("find_library() needs a name") };
                let mut found = None;
                if look {
                    found = c.find_library(&lib, &dirs, static_only, &tmp)?;
                    for h in &headers {
                        let code = format!("#include <{h}>\n");
                        if found.is_some() && !c.check(&code, Mode::Preprocess, &base(self, false), &tmp)? {
                            found = None;
                        }
                    }
                }
                self.log(format!("Library {lib} found: {}", yes(found.is_some())));
                if found.is_none() && required {
                    bail!("the library `{lib}` wasn't found");
                }
                if found.is_none() && disabler {
                    return Ok(Value::Disabler);
                }
                Value::Dep(Rc::new(Dep {
                    name: lib,
                    found: found.is_some(),
                    link_args: found.unwrap_or_default(),
                    version: "unknown".into(),
                    ..Dep::default()
                }))
            }
            _ => bail!("Kaon doesn't support the compiler method `{name}`"),
        };
        kw.end()?;
        Ok(v)
    }

    pub fn module_method(&mut self, module: &str, name: &str, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let what = format!("{module}.{name}()");
        let path = |i: &Interp, n: usize| -> R<String> {
            match args.get(n) {
                Some(Value::File(f)) => Ok(i.full_path(f)),
                Some(v) => Ok(slashes(&str_of(v, &what)?)),
                None => bail!("{what} takes more arguments"),
            }
        };
        let here = join(&self.src, &self.subdir);
        let full = |i: &Interp| -> R<String> {
            let p = path(i, 0)?;
            Ok(match p.strip_prefix("~/") {
                Some(r) => join(&slashes(&std::env::var("HOME").or(std::env::var("USERPROFILE")).unwrap_or_default()), r),
                None => normalize(&join(&here, &p)),
            })
        };
        let v: Value = match (module, name) {
            ("fs", "exists") => Value::Bool(std::path::Path::new(&full(self)?).exists()),
            ("fs", "is_file") => Value::Bool(is_file(&full(self)?)),
            ("fs", "is_dir") => Value::Bool(is_dir(&full(self)?)),
            ("fs", "is_symlink") => Value::Bool(std::path::Path::new(&full(self)?).is_symlink()),
            ("fs", "is_absolute") => Value::Bool(is_abs(&path(self, 0)?)),
            ("fs", "is_samepath") => {
                let real = |p: String| std::fs::canonicalize(join(&here, &p)).ok();
                let (a, b) = (real(path(self, 0)?), real(path(self, 1)?));
                Value::Bool(a.is_some() && a == b)
            }
            ("fs", "as_posix") => path(self, 0)?.replace("//", "/").into(),
            ("fs", "parent") => match dirname(&path(self, 0)?) {
                "" => ".".into(),
                d => d.into(),
            },
            ("fs", "name") => basename(&path(self, 0)?).into(),
            ("fs", "stem") => stem(&path(self, 0)?).into(),
            ("fs", "suffix") => match ext(&path(self, 0)?) {
                "" => "".into(),
                e => format!(".{e}").into(),
            },
            ("fs", "expanduser") => full(self)?.into(),
            ("fs", "replace_suffix") => {
                if args.len() < 2 {
                    bail!("{what} takes 2 arguments");
                }
                let p = path(self, 0)?;
                let e = ext(&p);
                let base = if e.is_empty() { p.as_str() } else { &p[..p.len() - e.len() - 1] };
                format!("{base}{}", str_of(&args[1], &what)?).into()
            }
            ("fs", "relative_to") => {
                let (a, b) = (join(&here, &path(self, 0)?), join(&here, &path(self, 1)?));
                relative(&a, &b).unwrap_or(a).into()
            }
            ("fs", "size") => {
                let p = full(self)?;
                Value::Int(std::fs::metadata(&p).map_err(|e| format!("{p}: {e}"))?.len() as i64)
            }
            ("fs", "read") => {
                kw.ignore(&["encoding"]);
                let p = full(self)?;
                self.regen.push(p.clone());
                read(&p)?.into()
            }
            ("python", "find_installation") => {
                let (required, look) = kw.required(true)?;
                kw.ignore(&["disabler", "modules", "pure"]);
                let name = args.first().map(|v| str_of(v, &what)).transpose()?.unwrap_or_else(|| "python3".into());
                let mut cmd = Vec::new();
                let names = if matches!(name.as_str(), "python" | "python3") {
                    vec!["python3".to_string(), "python".to_string()]
                } else {
                    vec![name.clone()]
                };
                for n in names.iter().filter(|_| look) {
                    let p = self.find_program(n, &[])?;
                    if p.cmd.is_empty() {
                        continue;
                    }
                    // The program in PATH may only be a launcher, which costs time on each use.
                    let ask: Vec<String> =
                        p.cmd.iter().cloned().chain(["-c".into(), "import sys; print(sys.executable)".into()]).collect();
                    let o = run(&ask, "", &[], None)?;
                    if o.code == 0 {
                        let exe = slashes(o.out.trim());
                        cmd = if is_file(&exe) { vec![exe] } else { p.cmd.clone() };
                        break;
                    }
                }
                if cmd.is_empty() && required {
                    bail!("Python (`{name}`) wasn't found");
                }
                self.log(format!("Program {name} found: {} ({})", yes_no(!cmd.is_empty()), cmd.join(" ")));
                Value::Program(Rc::new(Program { name, cmd }))
            }
            ("windows", "compile_resources") => self.compile_resources(&args, &mut kw)?,
            ("rust", "test") => self.rust_test(&args, &mut kw)?,
            ("rust", "proc_macro") => {
                kw.set("rust_crate_type", "proc-macro".into());
                let flat = args.iter().flat_map(Value::flatten).collect();
                return self.build_target(Kind::Shared, flat, kw);
            }
            ("fs", "copyfile") => {
                let Some(from) = args.first() else { bail!("{what} needs a file") };
                let from = self.source_file(from)?;
                let to = args.get(1).map(|v| str_of(v, &what)).transpose()?;
                self.no_install(&mut kw)?;
                let kaon = std::env::current_exe().map_err(|e| e.to_string())?;
                let kaon = slashes(&kaon.to_string_lossy());
                let c = Rc::new(Custom {
                    name: to.clone().unwrap_or_else(|| basename(&from.path).into()),
                    subdir: self.subdir.clone(),
                    outputs: vec![to.unwrap_or_else(|| basename(&from.path).into())],
                    inputs: vec![Value::File(Rc::new(from))],
                    command: vec![
                        Value::Program(Rc::new(Program { name: "kaon".into(), cmd: vec![kaon, "copy".into()] })),
                        "@INPUT@".into(),
                        "@OUTPUT@".into(),
                    ],
                    depfile: None,
                    depend_files: vec![],
                    depends: vec![],
                    depend_env: vec![],
                    always_stale: false,
                    build_by_default: false,
                    capture: false,
                    feed: false,
                    console: false,
                    env: vec![],
                    description: String::new(),
                    run_only: false,
                });
                self.targets.push(AnyTarget::Custom(c.clone()));
                Value::Custom(c)
            }
            ("pkgconfig", "generate") => self.pkgconfig_generate(&args, &mut kw)?,
            _ => bail!("Kaon doesn't support {what}"),
        };
        kw.end()?;
        Ok(v)
    }

    fn pkgconfig_generate(&mut self, args: &[Value], kw: &mut Kw) -> R<Value> {
        let mut primary_name = String::new();
        let mut libs: Vec<String> = Vec::new();
        let collect_lib = |v: &Value, out: &mut Vec<String>, primary: &mut String| {
            match v {
                Value::Target(t) => {
                    if primary.is_empty() {
                        *primary = t.name.clone();
                    }
                    out.push(format!("-l{}", t.name));
                }
                Value::BothLibs(b) => {
                    if primary.is_empty() {
                        *primary = b.shared.name.clone();
                    }
                    out.push(format!("-l{}", b.shared.name));
                }
                Value::Str(s) => out.push(s.to_string()),
                Value::Dep(d) => {
                    if !d.name.is_empty() {
                        out.push(format!("-l{}", d.name));
                    }
                }
                _ => {}
            }
        };
        for a in args.iter().flat_map(Value::flatten) {
            collect_lib(&a, &mut libs, &mut primary_name);
        }
        for a in kw.list("libraries").iter().flat_map(Value::flatten) {
            collect_lib(&a, &mut libs, &mut primary_name);
        }
        let mut libs_priv = Vec::new();
        for a in kw.list("libraries_private").iter().flat_map(Value::flatten) {
            let mut dummy = String::new();
            collect_lib(&a, &mut libs_priv, &mut dummy);
        }
        let name = kw.str("name")?.unwrap_or_else(|| {
            if !primary_name.is_empty() { primary_name.clone() } else { self.project_name.clone() }
        });
        let filebase = kw.str("filebase")?.unwrap_or_else(|| name.clone());
        let version = kw.str("version")?.unwrap_or_else(|| self.project_version.clone());
        let description = kw.str("description")?.unwrap_or_else(|| format!("{name} library"));
        let url = kw.str("url")?;
        let dataonly = kw.bool("dataonly", false)?;
        let extra_cflags = kw.strs("extra_cflags")?;
        let subdirs = kw.strs("subdirs")?;
        let req_names = |items: Vec<Value>| -> Vec<String> {
            items
                .iter()
                .flat_map(Value::flatten)
                .filter_map(|v| match v {
                    Value::Str(s) => Some(s.to_string()),
                    Value::Dep(d) if !d.name.is_empty() => Some(d.name.clone()),
                    Value::Target(t) => Some(t.name.clone()),
                    Value::BothLibs(b) => Some(b.shared.name.clone()),
                    _ => None,
                })
                .collect()
        };
        let requires = req_names(kw.list("requires"));
        let requires_priv = req_names(kw.list("requires_private"));
        let mut vars: Vec<(String, String)> = Vec::new();
        for key in ["variables", "unescaped_variables"] {
            if let Some(v) = kw.take(key) {
                match v {
                    Value::Dict(d) => {
                        for (k, val) in d.iter() {
                            if let Value::Str(s) = val {
                                vars.push((k.to_string(), s.to_string()));
                            }
                        }
                    }
                    Value::Array(a) => {
                        for item in a.iter() {
                            if let Value::Str(s) = item
                                && let Some((k, val)) = s.split_once('=')
                            {
                                vars.push((k.trim().to_string(), val.trim().to_string()));
                            }
                        }
                    }
                    Value::Str(s) => {
                        if let Some((k, val)) = s.split_once('=') {
                            vars.push((k.trim().to_string(), val.trim().to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        kw.ignore(&["install_dir", "d_module_versions"]);

        let opt_s = |i: &Interp, k: &str, def: &str| -> String {
            match i.get_option(k) {
                Ok(Value::Str(s)) => s.to_string(),
                _ => def.to_string(),
            }
        };
        let prefix = opt_s(self, "prefix", "/usr/local");
        let libdir = opt_s(self, "libdir", "lib");
        let includedir = opt_s(self, "includedir", "include");

        let render = |uninstalled: bool| -> String {
            let mut out = String::new();
            if !dataonly {
                if uninstalled {
                    out.push_str(&format!("prefix={}\n", self.build));
                    out.push_str(&format!("srcdir={}\n", self.src));
                    out.push_str("libdir=${prefix}\n");
                    out.push_str("includedir=${srcdir}\n");
                } else {
                    out.push_str(&format!("prefix={prefix}\n"));
                    out.push_str(&format!("includedir=${{prefix}}/{includedir}\n"));
                    out.push_str(&format!("libdir=${{prefix}}/{libdir}\n"));
                }
            }
            for (k, v) in &vars {
                out.push_str(&format!("{k}={v}\n"));
            }
            out.push_str(&format!("\nName: {name}\nDescription: {description}\n"));
            if !version.is_empty() {
                out.push_str(&format!("Version: {version}\n"));
            }
            if let Some(u) = &url {
                out.push_str(&format!("URL: {u}\n"));
            }
            if !requires.is_empty() {
                out.push_str(&format!("Requires: {}\n", requires.join(", ")));
            }
            if !requires_priv.is_empty() {
                out.push_str(&format!("Requires.private: {}\n", requires_priv.join(", ")));
            }
            if !dataonly && !libs.is_empty() {
                out.push_str(&format!("Libs: -L${{libdir}} {}\n", libs.join(" ")));
            }
            if !dataonly && !libs_priv.is_empty() {
                out.push_str(&format!("Libs.private: {}\n", libs_priv.join(" ")));
            }
            let mut cflags: Vec<String> = Vec::new();
            if !dataonly {
                if subdirs.is_empty() {
                    cflags.push("-I${includedir}".to_string());
                } else {
                    for sd in &subdirs {
                        cflags.push(format!("-I${{includedir}}/{sd}"));
                    }
                }
            }
            cflags.extend(extra_cflags.iter().cloned());
            if !cflags.is_empty() {
                out.push_str(&format!("Cflags: {}\n", cflags.join(" ")));
            }
            out
        };

        let pc_path = join(&self.build, &format!("meson-private/{filebase}.pc"));
        write_if_changed(&pc_path, &render(false))?;
        let uninst_path = join(&self.build, &format!("kaon-uninstalled/{filebase}-uninstalled.pc"));
        write_if_changed(&uninst_path, &render(true))?;
        Ok(Value::Void)
    }

    fn compile_resources(&mut self, args: &[Value], kw: &mut Kw) -> R<Value> {
        let what = "windows.compile_resources()";
        let mut names = vec!["windres".to_string()];
        // xclang's goes with its compiler, unless a machine file or the project names another one.
        if !self.binaries.contains_key("windres")
            && !self.program_overrides.contains_key("windres")
            && let Some(p) =
                self.compilers.values().find_map(|c| crate::xclang::tool_for(&c.link_cmd[0], "llvm-windres"))
        {
            names.insert(0, p);
        }
        if let Ok(v) = std::env::var("WINDRES") {
            names.insert(0, v);
        }
        // A cross toolchain's has the target in its name, next to its compiler.
        if let Some(c) = self.compilers.values().next()
            && let Some((dir, target)) = which(&c.link_cmd[0]).as_deref().and_then(|p| p.rsplit_once('/')).and_then(
                |(d, f)| Some((d.to_string(), stem(f).rsplit_once('-')?.0.to_string())),
            )
        {
            names.insert(0, format!("{dir}/{target}-windres"));
        }
        let mut windres = None;
        for n in names {
            let p = self.find_program(&n, &[])?;
            if !p.cmd.is_empty() {
                windres = Some(p);
                break;
            }
        }
        let Some(windres) = windres else { bail!("{what} needs windres") };
        let mut extra = kw.strs("args")?;
        for i in self.include_list(kw.list("include_directories"))? {
            for d in &i.dirs {
                let rel = join(&i.curdir, d);
                extra.push(format!("-I{}", join(&self.src, &rel)));
                extra.push(format!("-I{}", join(&self.build, &rel)));
            }
        }
        let mut depend_files = Vec::new();
        for f in kw.list("depend_files") {
            depend_files.push(self.source_file(&f)?);
        }
        let depends = kw.list("depends");
        let mut out = Vec::new();
        for v in args.iter().flat_map(Value::flatten) {
            let f = self.source_file(&v)?;
            let id: String = f.path.replace(['/', '\\', ':'], "_");
            let output = format!("{id}_{}.o", stem(&f.path));
            let mut command = vec![Value::Program(windres.clone())];
            command.extend(extra.iter().map(|a| Value::from(a.as_str())));
            for a in [
                "@INPUT@",
                "@OUTPUT@",
                "--preprocessor-arg=-MD",
                "--preprocessor-arg=-MQ@OUTPUT@",
                "--preprocessor-arg=-MF@DEPFILE@",
            ] {
                command.push(a.into());
            }
            let c = Rc::new(Custom {
                name: basename(&f.path).to_string(),
                subdir: self.subdir.clone(),
                inputs: vec![Value::File(Rc::new(f.clone()))],
                depfile: Some(format!("{output}.d")),
                outputs: vec![output],
                command,
                depend_files: depend_files.clone(),
                depends: depends.clone(),
                depend_env: vec![],
                always_stale: false,
                build_by_default: false,
                capture: false,
                feed: false,
                console: false,
                env: vec![],
                description: format!("Compiling Windows resource {}", f.path),
                run_only: false,
            });
            self.targets.push(AnyTarget::Custom(c.clone()));
            out.push(Value::Custom(c));
        }
        Ok(Value::Array(Rc::new(out)))
    }
}

fn yes_no(b: bool) -> String {
    if b { crate::paint("YES", 32) } else { crate::paint("NO", 31) }
}

/// A value as text for an option.
fn option_text(v: &Value) -> String {
    match v {
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(|v| v.display(false)).collect();
            crate::options::encode_array_opt(&items)
        }
        v => v.display(false),
    }
}

/// `default_options`, as a dictionary or as strings with `option=value`.
fn default_options(v: Option<Value>) -> R<Vec<(String, String)>> {
    match v {
        Some(Value::Dict(d)) => Ok(d.iter().map(|(k, v)| (k.to_string(), option_text(v))).collect()),
        Some(v) => v
            .flatten()
            .iter()
            .map(|v| {
                let s = str_of(v, "`default_options`")?;
                let Some((k, v)) = s.split_once('=') else { bail!("`{s}` is not option=value") };
                Ok((k.to_string(), v.to_string()))
            })
            .collect(),
        None => Ok(vec![]),
    }
}

fn target_list(v: Vec<Value>, what: &str) -> R<Vec<Rc<Target>>> {
    v.into_iter()
        .map(|v| match v {
            Value::Target(t) if t.kind != Kind::Executable => Ok(t),
            Value::BothLibs(b) => Ok(b.shared.clone()),
            v => bail!("`{what}` can't have {}", v.type_name()),
        })
        .collect()
}

fn dep_list(v: Vec<Value>) -> R<Vec<Rc<Dep>>> {
    v.into_iter()
        .filter(|v| !matches!(v, Value::Str(s) if s.is_empty()))
        .map(|v| match v {
            Value::Dep(d) => Ok(d),
            v => bail!("`dependencies` can't have {}", v.type_name()),
        })
        .collect()
}

fn config_header(conf: &ConfData, c: bool, macro_name: Option<&str>) -> R<String> {
    if !c {
        bail!("configure_file(): Kaon only supports the output format `c`");
    }
    let mut out = String::from("/*\n * Autogenerated by Kaon.\n * Do not edit, your changes will be lost.\n */\n\n");
    match macro_name {
        Some(m) => out += &format!("#ifndef {m}\n#define {m}\n\n"),
        None => out += "#pragma once\n\n",
    }
    for (k, (v, description)) in &conf.values {
        if !description.is_empty() {
            out += &format!("/* {description} */\n");
        }
        out += &match v {
            Value::Bool(true) => format!("#define {k}\n\n"),
            Value::Bool(false) => format!("#undef {k}\n\n"),
            Value::Int(_) | Value::Str(_) => format!("#define {k} {}\n\n", v.display(false)),
            v => bail!("`{k}` in the configuration data can't be {}", v.type_name()),
        };
    }
    if macro_name.is_some() {
        out += "#endif\n";
    }
    Ok(out)
}

/// Replaces `@NAME@` and `#mesondefine NAME`. Returns the names that aren't set, too.
fn substitute(text: &str, conf: &ConfData) -> R<(String, Vec<String>)> {
    let mut missing = Vec::new();
    let mut value = |name: &str| match conf.values.get(name) {
        Some((v, _)) => v.display(false),
        None => {
            if !missing.iter().any(|m| m == name) {
                missing.push(name.to_string());
            }
            String::new()
        }
    };
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("#mesondefine") {
            let words: Vec<&str> = line.split_whitespace().collect();
            let [_, name] = words.as_slice() else { bail!("#mesondefine needs one name: {}", line.trim()) };
            out += &match conf.values.get(*name) {
                None => format!("/* #undef {name} */\n"),
                Some((Value::Bool(true), _)) => format!("#define {name}\n"),
                Some((Value::Bool(false), _)) => format!("#undef {name}\n"),
                Some((v, _)) => format!("{}\n", format!("#define {name} {}", v.display(false)).trim_end()),
            };
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find('@') {
            let slashes = rest[..at].bytes().rev().take_while(|b| *b == b'\\').count();
            let after = &rest[at + 1..];
            let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
            let len = after.find(|c| !is_name(c)).unwrap_or(after.len());
            // Pairs of backslashes before an `@` stand for one each.
            out.push_str(&rest[..at - slashes]);
            out.push_str(&"\\".repeat(slashes / 2));
            if slashes % 2 == 0 && len > 0 && after[len..].starts_with('@') {
                out += &value(&after[..len]);
                rest = &after[len + 1..];
            } else if slashes % 2 == 1 && len > 0 && after[len..].starts_with("\\@") {
                out += &format!("@{}@", &after[..len]);
                rest = &after[len + 2..];
            } else {
                if slashes % 2 == 1 {
                    out.push('\\');
                }
                out.push('@');
                rest = after;
            }
        }
        out.push_str(rest);
    }
    Ok((out, missing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_files() {
        let mut c = ConfData::default();
        c.values.insert("A".into(), (Value::Int(1), String::new()));
        c.values.insert("B".into(), ("x y".into(), "why".into()));
        c.values.insert("C".into(), (Value::Bool(false), String::new()));
        let (s, missing) = match substitute("a@A@ @B@@ \\@A\\@ \\\\@A@ @N@\n#mesondefine C\n#mesondefine D\n", &c) {
            Ok(r) => r,
            Err(e) => panic!("{}", e.msg),
        };
        assert_eq!(s, "a1 x y@ @A@ \\1 \n#undef C\n/* #undef D */\n");
        assert_eq!(missing, ["N"]);
        let h = config_header(&c, true, None).unwrap_or_else(|e| panic!("{}", e.msg));
        assert!(h.ends_with("#pragma once\n\n#define A 1\n\n/* why */\n#define B x y\n\n#undef C\n\n"));
    }
}
