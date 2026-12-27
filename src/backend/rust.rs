//! Rust targets. `rustc` compiles and links a crate in one step.

use super::*;
use crate::rustc::{Rustc, crate_name};

/// The name by which `t` knows the crate of the library `lib`.
fn name_in(t: &Target, lib: &Target) -> String {
    let own = crate_name(&lib.name);
    let map = t.rust.as_ref().map(|r| r.names.as_slice()).unwrap_or(&[]);
    map.iter().find(|(k, _)| *k == lib.name || *k == own).map_or(own, |(_, v)| crate_name(v))
}

/// Libraries that `t` uses, directly or not. Rust also needs to find those that are only used by others.
fn all_libraries(t: &Rc<Target>, out: &mut Vec<Rc<Target>>) {
    for l in t.link_with.iter().chain(&t.link_whole) {
        if !out.iter().any(|o| Rc::ptr_eq(o, l)) {
            out.push(l.clone());
            all_libraries(l, out);
        }
    }
}

impl Backend<'_> {
    /// Whether a program or library uses the shared version of Rust's standard library.
    pub(super) fn dynamic_std(&self, t: &Target) -> bool {
        let Some(r) = &t.rust else { return false };
        matches!(r.crate_type.as_str(), "dylib" | "proc-macro")
            || r.crate_type != "staticlib" && self.opt(t, "rust_dynamic_std") == "true"
            || t.link_with.iter().chain(&t.link_whole).any(|l| {
                l.rust.as_ref().is_some_and(|r| r.crate_type != "proc-macro") && self.dynamic_std(l)
            })
    }

    pub(super) fn rust_rules(&mut self) {
        let Some(r) = &self.i.rust else { return };
        // The target is among the arguments, as procedural macros are for the machine that builds.
        write!(
            self.out,
            "rule rust_COMPILER\n  command = {} $ARGS $in\n  deps = gcc\n  depfile = $DEPFILE\n  \
             description = Compiling Rust crate $out\n\n",
            escape(&command(&r.host_cmd))
        )
        .unwrap();
    }

    fn rust_args(&self, t: &Target, r: &Rustc, crate_type: &str) -> Vec<String> {
        let i = self.i;
        let mut a: Vec<String> = Vec::new();
        let mut add = |s: &[&str]| a.extend(s.iter().map(|s| s.to_string()));
        let proc_macro = crate_type == "proc-macro";
        if !proc_macro {
            let targs: Vec<&str> = r.target_args.iter().map(String::as_str).collect();
            add(&targs);
        }
        add(&["--crate-name", &crate_name(&t.name), "--crate-type", crate_type]);
        let edition = self.opt(t, "rust_std");
        if edition != "none" {
            add(&[&format!("--edition={edition}")]);
        }
        add(&[&format!("--color={}", self.opt(t, "b_colorout"))]);
        let ndebug = match self.opt(t, "b_ndebug").as_str() {
            "true" => true,
            "if-release" => matches!(i.opts.text("buildtype").as_str(), "release" | "plain"),
            _ => false,
        };
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        add(&["-C", &format!("debug-assertions={}", yes_no(!ndebug))]);
        add(&["-C", &format!("overflow-checks={}", yes_no(self.opt(t, "rust_overflow_checks") == "true"))]);
        if self.opt(t, "b_lto") == "true" && matches!(crate_type, "bin" | "cdylib" | "staticlib") {
            add(&["-C", if self.opt(t, "b_lto_mode") == "thin" { "lto=thin" } else { "lto" }]);
        } else if self.opt(t, "b_lto") != "true" {
            add(&["-C", "embed-bitcode=no"]);
        }
        match self.opt(t, "optimization").as_str() {
            "plain" | "0" => {}
            "g" => add(&["-C", "opt-level=0"]),
            o => add(&["-C", &format!("opt-level={o}")]),
        }
        if self.opt(t, "debug") == "true" {
            add(&["-g"]);
        }
        match self.opt(t, "warning_level").as_str() {
            "0" => add(&["--cap-lints", "allow"]),
            "3" | "everything" => add(&["-W", "warnings"]),
            _ => {}
        }
        if self.opt(t, "werror") == "true" {
            add(&["-D", "warnings"]);
        }
        let panic = self.opt(t, "rust_panic");
        // The compiler catches the panics of procedural macros.
        if panic != "none" && !proc_macro {
            add(&["-C", &format!("panic={panic}")]);
        }
        let units = self.opt(t, "rust_codegen_units");
        if units != "0" {
            add(&["-C", &format!("codegen-units={units}")]);
        }
        // Tells apart crates of the same name.
        add(&["-C", &format!("metadata={}", &sha1(&t.output())[..16])]);
        if !proc_macro
            && let Some((phase, p)) = self.pgo_info(t)
        {
            add(&["-C", &format!("profile-{phase}={p}")]);
        }
        a.extend(i.project_args.get(&(t.subproject.clone(), "rust", t.native)).into_iter().flatten().cloned());
        a.extend(i.global_args.get(&("rust", t.native)).into_iter().flatten().cloned());
        a.extend(i.opts.list("rust_args"));
        a
    }

    /// `objects` are those of sources in other languages.
    pub(super) fn rust_target(&mut self, t: &Rc<Target>, sources: &[String], objects: &[String], order: &str) -> R<()> {
        let i = self.i;
        let Some(r) = i.rust.clone() else { bail!("`{}` has Rust sources, but the project doesn't use `rust`", t.name) };
        let info = t.rust.as_ref().unwrap();
        let crate_type = info.crate_type.as_str();
        let (is_static, proc_macro) = (t.kind == Kind::Static, crate_type == "proc-macro");
        let main = &sources[0];
        let out = t.output();
        let depfile = format!("{}/{}.d", t.private_dir(), crate_name(&t.name));
        let mut args = self.rust_args(t, &r, crate_type);
        args.extend(["--emit".into(), format!("dep-info={depfile}"), "--emit".into(), format!("link={out}")]);
        args.extend(t.args.get("rust").into_iter().flatten().cloned());
        let link = |args: &mut Vec<String>, a: &str| args.extend(["-C".to_string(), format!("link-arg={a}")]);

        let mut libs = Vec::new();
        all_libraries(t, &mut libs);
        let has_cpp = has_cpp(i, t);
        if !is_static && !proc_macro {
            // The linker is called through the compiler of the other languages, so that it finds their libraries.
            let c = if has_cpp { i.compilers.get("cpp") } else { None };
            if let Some(c) = c.or_else(|| i.compilers.get("c")).or_else(|| i.compilers.values().next()) {
                if r.msvc() {
                    args.extend(crate::xclang::rust_msvc_link_args(c));
                } else {
                    args.extend(["-C".to_string(), format!("linker={}", c.link_cmd[0])]);
                    for a in c.link_cmd[1..].iter().chain(&i.opts.list(&format!("{}_link_args", c.lang))) {
                        link(&mut args, a);
                    }
                    args.extend(crate::xclang::rust_link_args(c, &r.target));
                }
            }
            args.push("-Cdefault-linker-libraries".into());
        }

        let mut deps: Vec<String> = objects.to_vec();
        if is_static && !objects.is_empty() {
            bail!("the Rust library `{}` can't have sources in other languages. Put them in a library of their own", t.name);
        }
        for o in objects {
            link(&mut args, o);
        }
        // In the order of the linker's command line: what uses something comes first.
        let direct = |l: &Rc<Target>| t.link_with.iter().chain(&t.link_whole).any(|d| Rc::ptr_eq(d, l));
        let whole = |l: &Rc<Target>| t.link_whole.iter().any(|d| Rc::ptr_eq(d, l));
        let mut linked = Vec::new();
        collect_libraries(t, &mut linked);
        linked.extend(t.link_whole.iter().cloned());
        let mut dirs: Vec<String> = Vec::new();
        for l in &libs {
            let dir = if l.subdir.is_empty() { "." } else { &l.subdir };
            let dir = format!("-L{dir}");
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
            if l.rust_abi() {
                deps.push(l.output());
                if direct(l) {
                    args.extend(["--extern".to_string(), format!("{}={}", name_in(t, l), l.output())]);
                }
            }
        }
        for l in linked.iter().filter(|l| !l.rust_abi()) {
            let file = self.link_file(l);
            deps.push(file.clone());
            if is_static {
                // It stays a library of its own, which what uses this one links with. As a whole, it's put into this one.
                let kind = match (l.kind, whole(l)) {
                    (Kind::Static, true) => "static:+verbatim",
                    (Kind::Static, false) => "static:-bundle,+verbatim",
                    _ => "dylib:+verbatim",
                };
                args.push(format!("-l{kind}={}", basename(&file)));
            } else if whole(l) && r.msvc() {
                link(&mut args, &format!("/WHOLEARCHIVE:{file}"));
            } else if whole(l) && i.machine.darwin() {
                link(&mut args, &format!("-Wl,-force_load,{file}"));
            } else if whole(l) {
                for a in ["-Wl,--whole-archive", &file, "-Wl,--no-whole-archive"] {
                    link(&mut args, a);
                }
            } else {
                link(&mut args, &file);
            }
        }
        if !is_static {
            for o in self.std_objects_of(t) {
                link(&mut args, &o);
                deps.push(o);
            }
        }
        args.extend(dirs);
        for l in t.link_args.iter().chain(&i.opts.list("rust_link_args")) {
            link(&mut args, l);
        }
        for l in i.project_link_args.get(&(t.subproject.clone(), "rust", t.native)).into_iter().flatten() {
            link(&mut args, l);
        }
        let mut external = Vec::new();
        external_deps(t, &mut external);
        for a in external.iter().flat_map(|d| &d.link_args) {
            if a.starts_with("-L") { args.push(a.clone()) } else { link(&mut args, a) }
        }

        let dynamic = self.dynamic_std(t);
        if dynamic {
            args.extend(["-C".to_string(), "prefer-dynamic".into()]);
        }
        let (win, mac) = (i.machine.windows(), i.machine.darwin());
        let mut implicit = String::new();
        if t.kind == Kind::Shared && !proc_macro {
            if win {
                implicit = format!(" | {}", path(&self.link_file(t)));
            } else {
                let name = if mac { "-Wl,-install_name,@rpath/" } else { "-Wl,-soname," };
                link(&mut args, &format!("{name}{}", t.filename));
            }
        }
        if !win && !is_static {
            // Where the program finds its libraries at run time.
            let mut paths = Vec::new();
            for l in libs.iter().filter(|l| l.kind == Kind::Shared) {
                let rel = relative(&join(&i.build, &l.subdir), &join(&i.build, &t.subdir)).unwrap_or(".".into());
                paths.push(format!("{}/{rel}", if mac { "@loader_path" } else { "$ORIGIN" }));
            }
            if dynamic {
                paths.push(r.lib_dir.clone());
            }
            let mut seen = HashSet::new();
            for p in paths.into_iter().filter(|p| seen.insert(p.clone())) {
                link(&mut args, &format!("-Wl,-rpath,{p}"));
            }
        }
        if win && t.kind == Kind::Executable && t.win_subsystem != "console" {
            let s = &t.win_subsystem;
            link(&mut args, &if r.msvc() { format!("/SUBSYSTEM:{s}") } else { format!("-Wl,--subsystem,{s}") });
        }

        for d in &t.link_depends {
            deps.extend(self.outputs_of(d)?);
        }
        if !proc_macro
            && let Some(("use", merged)) = self.pgo_info(t)
        {
            deps.push(merged);
        }
        let mut seen = HashSet::new();
        deps.retain(|d| seen.insert(d.clone()));
        // The other sources are modules, which the compiler finds. Generated ones have to be there before.
        let more = sources[1..].iter().filter(|s| !s.starts_with("..") && !is_abs(s));
        let order = format!("{order}{}{}", if order.is_empty() { " ||" } else { "" }, paths(more));
        let order = if order.trim() == "||" { String::new() } else { order };
        let deps = if deps.is_empty() { String::new() } else { format!(" |{}", paths(&deps)) };
        write!(
            self.out,
            "build {}{implicit}: rust_COMPILER {}{deps}{order}\n  ARGS = {}\n  DEPFILE = {}\n\n",
            path(&out),
            path(main),
            escape(&command(&args)),
            escape(&depfile)
        )
        .unwrap();

        let crates: Vec<Json> = libs
            .iter()
            .filter(|l| l.rust_abi() && direct(l))
            .filter_map(|l| {
                let n = self.crates.iter().position(|c| c["crate_id"] == l.output().as_str())?;
                Some(json!({"crate": n, "name": name_in(t, l)}))
            })
            .collect();
        let edition = match self.opt(t, "rust_std").as_str() {
            "none" => "2015".to_string(),
            e => e.to_string(),
        };
        let cfg: Vec<&String> = args.windows(2).filter(|w| w[0] == "--cfg").map(|w| &w[1]).collect();
        let mut entry = json!({
            "crate_id": out, "display_name": crate_name(&t.name), "root_module": normalize(&join(&i.build, main)),
            "edition": edition, "deps": crates, "cfg": cfg, "is_workspace_member": t.subproject.is_empty(),
            "is_proc_macro": proc_macro, "target": r.target,
        });
        if proc_macro {
            entry["proc_macro_dylib_path"] = json!(join(&i.build, &t.output()));
        }
        self.crates.push(entry);
        Ok(())
    }

    /// For rust-analyzer, which can't read the build files. It finds the file through the folder it's in.
    pub(super) fn write_rust_project(&self) -> R<()> {
        let Some(r) = self.i.rust.as_ref().filter(|_| !self.crates.is_empty()) else { return Ok(()) };
        let mut crates = self.crates.clone();
        for c in &mut crates {
            c.as_object_mut().unwrap().remove("crate_id");
        }
        let project = json!({
            "sysroot": r.sysroot, "sysroot_src": format!("{}/lib/rustlib/src/rust/library", r.sysroot), "crates": crates,
        });
        write_if_changed(&join(&self.i.build, "rust-project.json"), &format!("{project:#}\n"))?;
        Ok(())
    }
}
