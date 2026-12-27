//! Writes `build.shuriken` and `compile_commands.json`.

mod rust;

use crate::interp::*;
use crate::simd::{ByteSet, replace_into};
use crate::toolchain::*;
use crate::util::*;
use crate::value::*;
use crate::json;
use crate::json::Value as Json;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

/// Compiler arguments where later ones override earlier ones, as in Meson: `-I` and `-L` go in front of the earlier
/// ones, what is repeated is only kept where it has an effect, and nothing that depends on its position is moved.
#[derive(Default)]
struct ArgList {
    pre: Vec<String>,
    main: Vec<String>,
    seen_unique: HashSet<String>,
}

#[derive(PartialEq)]
enum Dedup {
    /// Position matters.
    No,
    /// Once is enough: the first one stays.
    Unique,
    /// The last one counts.
    Override,
}

fn dedup(a: &str) -> Dedup {
    const OVERRIDE: &[&str] = &["-I", "-isystem", "-L", "-D", "-U"];
    // Those without a value are followed by one, so they can't be taken on their own.
    if OVERRIDE.contains(&a) {
        return Dedup::No;
    }
    if OVERRIDE.iter().any(|p| a.starts_with(p)) {
        return Dedup::Override;
    }
    let unique = ["-c", "-S", "-E", "-pipe", "-pthread", "-Wl,--export-dynamic"].contains(&a)
        || ["-l", "-Wl,-l", "-Wl,-rpath,", "-Wl,-rpath-link,"].iter().any(|p| a.starts_with(p))
        || is_library(a)
        || basename(a).starts_with("lib") && a.contains(".so.");
    if unique { Dedup::Unique } else { Dedup::No }
}

impl ArgList {
    fn add<S: AsRef<str>>(&mut self, args: impl IntoIterator<Item = S>) {
        let mut front = Vec::new();
        for a in args {
            let a = a.as_ref();
            match dedup(a) {
                Dedup::Unique => {
                    if !self.seen_unique.insert(a.to_string()) {
                        continue;
                    }
                }
                Dedup::Override if a.starts_with("-I") || a.starts_with("-L") => {
                    front.push(a.to_string());
                    continue;
                }
                _ => {}
            }
            self.main.push(a.to_string());
        }
        self.pre.splice(..0, front);
    }

    /// Adds link arguments, keeping all `-l` and `-L` after the others and in their order.
    fn add_link<S: AsRef<str>>(&mut self, args: impl IntoIterator<Item = S>) {
        let (libs, other): (Vec<String>, Vec<String>) = args
            .into_iter()
            .map(|a| a.as_ref().to_string())
            .partition(|a| a.starts_with("-l") || a.starts_with("-L"));
        self.add(other);
        self.main.extend(libs);
    }

    fn finish(self) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(self.pre.len() + self.main.len());
        let mut seen: HashSet<String> = HashSet::new();
        for a in self.pre {
            if seen.insert(a.clone()) {
                out.push(a);
            }
        }
        // Of repeated ones the last counts, so go through them from the end.
        let mut rest = Vec::with_capacity(self.main.len());
        for a in self.main.into_iter().rev() {
            if dedup(&a) != Dedup::Override || seen.insert(a.clone()) {
                rest.push(a);
            }
        }
        rest.reverse();
        out.extend(rest);
        out
    }
}

/// Quotes an argument for the shell, or on Windows for the program that gets the command line.
pub fn quote(a: &str) -> String {
    static PLAIN: ByteSet =
        ByteSet::new(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789@%+=:,./-_");
    static QUOTED: ByteSet = ByteSet::new(b" \t\n\"");
    if !WINDOWS {
        if !a.is_empty() && PLAIN.skip(a.as_bytes()) == a.len() {
            return a.to_string();
        }
        return format!("'{}'", a.replace('\'', "'\\''"));
    }
    if !a.is_empty() && QUOTED.find(a.as_bytes()) == a.len() {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        out.push(c);
    }
    out.push_str(&"\\".repeat(slashes));
    out.push('"');
    out
}

/// Escapes text for a value in a `.shuriken` file.
fn escape(s: &str) -> String {
    static SPECIAL: ByteSet = ByteSet::new(b"$\n");
    let mut out = String::with_capacity(s.len() + 8);
    replace_into(&mut out, s, &SPECIAL, |b| if b == b'$' { "$$" } else { "$^" });
    out
}

fn path_into(out: &mut String, p: &str) {
    static SPECIAL: ByteSet = ByteSet::new(b"$ :");
    replace_into(out, p, &SPECIAL, |b| match b {
        b'$' => "$$",
        b' ' => "$ ",
        _ => "$:",
    });
}

/// Escapes a path for a build statement.
fn path(p: &str) -> String {
    let mut out = String::with_capacity(p.len() + 8);
    path_into(&mut out, p);
    out
}

fn paths<'a>(p: impl IntoIterator<Item = &'a String>) -> String {
    let mut out = String::new();
    for p in p {
        out.push(' ');
        path_into(&mut out, p);
    }
    out
}

fn command(args: &[String]) -> String {
    args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}

/// In a response file, `\` and quotes are escaped, as GCC, Clang and LLVM's tools read them.
fn rsp(args: &[String]) -> String {
    static RSP_SPECIAL: ByteSet = ByteSet::new(b" \t\"'\\\n");
    let one = |a: &String| {
        if !a.is_empty() && !RSP_SPECIAL.has_any(a.as_bytes()) {
            return a.clone();
        }
        format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
    };
    args.iter().map(one).collect::<Vec<_>>().join(" ")
}

struct Archiver {
    cmd: Vec<String>,
    flags: String,
    msvc_lib: bool,
}

pub struct Backend<'a> {
    i: &'a Interp,
    out: String,
    /// Streamed JSON array for `compile_commands.json` (zero intermediate DOM allocations).
    compile_db: String,
    compile_db_count: usize,
    /// How many variables for arguments there are, as each has another name.
    variables: usize,
    /// Whether these folders are in the build folder.
    dirs: RefCell<HashMap<String, bool>>,
    /// Cached `library_files(name, dirs)` lookups across targets.
    lib_cache: RefCell<HashMap<(String, Vec<String>), Vec<String>>>,
    /// Rust crates, for `rust-project.json`.
    crates: Vec<Json>,
    ar: Option<Archiver>,
    /// Objects of each static library.
    archives: Vec<(String, Vec<String>)>,
    all: Vec<String>,
    objects: HashMap<*const Target, Rc<Vec<String>>>,
    outputs: HashSet<String>,
    /// Sources of targets with C++ modules. What they import decides the arguments, so a change configures again.
    module_sources: Vec<String>,
    /// For targets that import modules of the C++ library, the names and objects of these.
    std_objects: HashMap<*const Target, Vec<(String, String)>>,
    /// Built-from-source libc++/libc++abi/libunwind (and MSan runtime) when `b_runtimes=source` or `b_sanitize=memory`.
    built_runtime: Option<crate::runtimes::BuiltRuntime>,
}

/// Longer commands go through a response file.
const MAX_COMMAND: usize = if WINDOWS { 30_000 } else { 100_000 };

pub fn write(i: &Interp, kaon: &str) -> R<()> {
    let mut b = Backend {
        i,
        out: String::with_capacity(1 << 22),
        compile_db: String::with_capacity(1 << 18),
        compile_db_count: 0,
        variables: 0,
        dirs: RefCell::default(),
        lib_cache: RefCell::default(),
        crates: vec![],
        ar: None,
        archives: vec![],
        all: vec![],
        objects: HashMap::new(),
        outputs: HashSet::new(),
        module_sources: vec![],
        std_objects: HashMap::new(),
        built_runtime: None,
    };
    let has_msan = i.opts.list("b_sanitize").iter().any(|s| s.split(',').any(|x| x.trim() == "memory"));
    if (i.opts.text("b_runtimes") == "source" || has_msan)
        && let Some(c) = i.compilers.get("cpp").or_else(|| i.compilers.get("objcpp")).or_else(|| i.compilers.values().next())
        && c.xclang()
    {
        let bin_path = which(&c.link_cmd[0]).unwrap_or_default();
        let tree = dirname(dirname(&bin_path)).to_string();
        let target = crate::runtimes::target_of(c);
        let spec = crate::runtimes::RuntimeSpec {
            tree,
            target,
            system: i.machine.system.clone(),
            cpu_family: i.machine.cpu_family.clone(),
            stamp: c.stamp().to_string(),
            hardening: i.opts.text("b_libcxx_hardening"),
            abi_unstable: i.opts.text("b_libcxx_abi") == "unstable",
            exceptions: i.opts.text("cpp_eh") != "none",
            rtti: i.opts.text("cpp_rtti") == "true",
            msan: has_msan,
        };
        b.built_runtime = Some(crate::runtimes::ensure_runtime(&spec)?);
    }
    b.compile_db.push('[');
    b.rules(kaon)?;
    b.rust_rules();
    for t in &i.targets {
        match t {
            AnyTarget::Build(t) => b.build_target(t, kaon)?,
            AnyTarget::Custom(c) => b.custom_target(c, kaon)?,
        }
    }
    b.finish(kaon)
}

impl Backend<'_> {
    fn opt(&self, t: &Target, name: &str) -> String {
        if let Some((_, v)) = t.overrides.iter().rev().find(|(k, _)| k == name) {
            return v.clone();
        }
        let own = format!("{}:{name}", t.subproject);
        self.i.opts.text(if !t.subproject.is_empty() && self.i.opts.all.contains_key(&own) { &own } else { name })
    }

    /// Whether a target is a program for this machine in a build for another one. Options are for the latter then.
    fn for_build(&self, t: &Target) -> bool {
        t.native && self.i.cross
    }

    /// What the names of the rules for a language start with.
    fn rule(&self, t: &Target, lang: &str) -> String {
        format!("{lang}{}", if self.for_build(t) { "_FOR_BUILD" } else { "" })
    }

    fn compiler(&self, t: &Target, lang: &str, file: &str) -> R<Rc<Compiler>> {
        let all = if self.for_build(t) { &self.i.native_compilers } else { &self.i.compilers };
        let c = match lang {
            "asm" => all.get("c").or_else(|| all.get("cpp")),
            l => all.get(l),
        };
        match c {
            Some(c) => Ok(c.clone()),
            None => bail!("`{file}` needs the language `{lang}`, which the project doesn't use"),
        }
    }

    fn rules(&mut self, kaon: &str) -> R<()> {
        let links: usize = self.i.opts.text("backend_max_links").parse().unwrap_or(0);
        let o = &mut self.out;
        *o += "# Written by Kaon. Changes will be lost.\n\nshuriken_required_version = 1.14\n\n";
        let mut pool = "";
        if links > 0 {
            write!(o, "pool link_pool\n  depth = {links}\n\n").unwrap();
            pool = "  pool = link_pool\n";
        }
        let for_build = self.i.native_compilers.iter().map(|(l, c)| (format!("{l}_FOR_BUILD"), c));
        for (l, c) in self.i.compilers.iter().map(|(l, c)| (l.to_string(), c)).chain(for_build) {
            let (name, cmd) = (lang_name(c.lang), escape(&command(&c.cmd)));
            write!(
                o,
                "rule {l}_COMPILER\n  command = {cmd} $ARGS -MD -MQ $out -MF $out.d -o $out -c $in\n  deps = gcc\n  \
                 depfile = $out.d\n  description = Compiling {name} object $out\n\n\
                 rule {l}_PCH\n  command = {cmd} $ARGS -MD -MQ $out -MF $out.d -o $out -c $in\n  deps = gcc\n  \
                 depfile = $out.d\n  description = Precompiling header $in\n\n\
                 rule {l}_BMI\n  command = {cmd} $ARGS -MD -MQ $out -MF $out.d -o $out $in\n  deps = gcc\n  \
                 depfile = $out.d\n  description = Precompiling module $in\n\n"
            )
            .unwrap();
            let link = escape(&command(&c.link_cmd));
            write!(
                o,
                "rule {l}_LINKER\n  command = {link} -o $out $in $LINK_ARGS\n  description = Linking target $out\n{pool}\n\
                 rule {l}_LINKER_RSP\n  command = {link} @$out.rsp\n  rspfile = $out.rsp\n  \
                 rspfile_content = -o $out $in $LINK_ARGS\n  description = Linking target $out\n{pool}\n"
            )
            .unwrap();
        }
        let needs_ar = |t: &AnyTarget| matches!(t, AnyTarget::Build(t) if t.kind == Kind::Static && t.rust.is_none());
        if self.i.targets.iter().any(needs_ar) {
            let ar = self.archiver()?;
            let cmd = escape(&command(&ar.cmd));
            // `ar` only adds to a library: what is no longer part of it has to go first. On Windows, Kaon deletes the
            // libraries that this concerns when it writes this file, as each use of a shell takes time.
            let rm = if WINDOWS { "" } else { "rm -f $out && " };
            let o = &mut self.out;
            if ar.msvc_lib {
                write!(
                    o,
                    "rule STATIC_LINKER\n  command = {rm}{cmd} /NOLOGO /OUT:$out $in\n  description = Linking static target $out\n{pool}\n\
                     rule STATIC_LINKER_RSP\n  command = {rm}{cmd} /NOLOGO /OUT:$out @$out.rsp\n  rspfile = $out.rsp\n  \
                     rspfile_content = $in\n  description = Linking static target $out\n{pool}\n"
                )
                .unwrap();
            } else {
                write!(
                    o,
                    "rule STATIC_LINKER\n  command = {rm}{cmd} {f} $out $in\n  description = Linking static target $out\n{pool}\n\
                     rule STATIC_LINKER_RSP\n  command = {rm}{cmd} {f} $out @$out.rsp\n  rspfile = $out.rsp\n  \
                     rspfile_content = $in\n  description = Linking static target $out\n{pool}\n",
                    f = ar.flags
                )
                .unwrap();
            }
            self.ar = Some(ar);
        }
        let regen = escape(&command(&[kaon.to_string(), "regenerate".into(), self.i.build.clone()]));
        write!(
            self.out,
            "rule CUSTOM_COMMAND\n  command = $COMMAND\n  description = $DESC\n  restat = 1\n\n\
             rule CUSTOM_COMMAND_DEP\n  command = $COMMAND\n  deps = gcc\n  depfile = $DEPFILE\n  description = $DESC\n  \
             restat = 1\n\n\
             rule REGENERATE_BUILD\n  command = {regen}\n  description = Configuring again\n  generator = 1\n\n\
             build PHONY: phony\n\n"
        )
        .unwrap();
        Ok(())
    }

    fn archiver(&self) -> R<Archiver> {
        let given = self.i.binaries.get("ar").cloned();
        let env = std::env::var("AR").ok().filter(|a| !a.is_empty() && !self.i.cross);
        let clang = self.i.compilers.values().any(|c| c.id == "clang");
        let names: &[&str] = if clang { &["llvm-ar", "ar"] } else { &["gcc-ar", "ar"] };
        let cmd = given
            .or_else(|| env.map(|e| e.split_whitespace().map(str::to_string).collect()))
            .or_else(|| {
                let mut compilers = self.i.compilers.values();
                compilers.find_map(|c| crate::xclang::tool_for(&c.link_cmd[0], "llvm-ar")).map(|p| vec![p])
            })
            .or_else(|| names.iter().find(|n| which(n).is_some()).map(|n| vec![n.to_string()]));
        let Some(cmd) = cmd else { bail!("no archiver found: {} isn't in PATH", names.join(" or ")) };
        let ar_path = slashes(&cmd[0]);
        let ar_stem = stem(&ar_path);
        let msvc_lib = matches!(ar_stem.to_ascii_lowercase().as_str(), "lib" | "llvm-lib");
        if msvc_lib {
            return Ok(Archiver { cmd, flags: "/NOLOGO /OUT:".into(), msvc_lib: true });
        }
        let help = self.i.cache.ask(&cmd.iter().cloned().chain(["-h".to_string()]).collect::<Vec<_>>())?;
        let help = help.out + &help.err;
        let mut flags = "csr".to_string();
        if help.contains("[D]") {
            flags.push('D');
        }
        // Without copies of the objects, but rustc can't put such a library into its own.
        if help.contains("[T]") && !self.i.machine.darwin() && self.i.rust.is_none() {
            flags.push('T');
        }
        Ok(Archiver { cmd, flags, msvc_lib: false })
    }

    /// Generated files that a target's sources may include. As in Meson, those of the libraries it uses don't count.
    fn header_deps(&self, t: &Target) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (c, only) in &t.generated {
            for i in (0..c.outputs.len()).filter(|i| only.is_none_or(|o| o == *i)) {
                let o = c.output(i);
                if lang_of(&o).is_none() && !is_object(&o) && !is_library(&o) {
                    out.push(o);
                }
            }
        }
        let mut seen = HashSet::new();
        out.retain(|o| seen.insert(o.clone()));
        out
    }

    /// An include directory: the one in the build folder, if there is one, then the one in the source folder.
    fn include_args(&self, inc: &IncludeDirs, args: &mut ArgList) {
        let flag = |p: &str| {
            let p = if p.is_empty() { "." } else { p };
            if inc.system { vec!["-isystem".to_string(), p.to_string()] } else { vec![format!("-I{p}")] }
        };
        for d in inc.dirs.iter().rev() {
            let rel = join(&inc.curdir, d);
            args.add(flag(&normalize(&join(&self.i.to_src, &rel))));
            let built = |rel: &str| {
                let mut known = self.dirs.borrow_mut();
                *known.entry(rel.to_string()).or_insert_with(|| is_dir(&join(&self.i.build, rel)))
            };
            if !is_abs(&rel) && !normalize(&rel).starts_with("..") && built(&rel) {
                args.add(flag(&normalize(&rel)));
            }
        }
    }

    /// The argument for link-time optimization, if the options ask for it.
    fn lto(&self, t: &Target, c: &Compiler) -> Option<&'static str> {
        if self.opt(t, "b_lto") != "true" {
            return None;
        }
        // Thin is as good for most programs and much faster. With xclang, it's sure that the linker knows it.
        let thin = match self.opt(t, "b_lto_mode").as_str() {
            "thin" => true,
            "full" => false,
            _ => c.xclang(),
        };
        Some(if thin { "-flto=thin" } else { "-flto" })
    }

    /// xclang's C++ library for AddressSanitizer, if the target is C++ and uses that. It finds more than the usual one,
    /// such as reading past the end of a string but not of its memory.
    fn asan_library(&self, t: &Target, c: &Compiler) -> Option<(String, Option<String>)> {
        let on = c.lang.ends_with("pp") && self.opt(t, "b_sanitize").split(',').any(|s| s.trim() == "address");
        if on { c.asan_library() } else { None }
    }

    /// Compiles a module of the C++ library, `std` or `std.compat`, once for all targets with the same settings: Clang
    /// refuses modules that were made with others. Returns the module and its object.
    fn std_module(&mut self, t: &Target, c: &Compiler, name: &str) -> R<(String, String)> {
        let rt_manifest = if !self.for_build(t) {
            self.built_runtime.as_ref().and_then(|r| r.modules_manifest.clone())
        } else {
            None
        };
        let Some(manifest) = rt_manifest.or_else(|| c.module_manifest()) else {
            bail!("`{}` imports `{name}`, but the C++ library of {} has no modules that Kaon knows", t.name, c.link_cmd[0]);
        };
        let about: Json = json::from_str(&read(&manifest)?).map_err(|e| format!("{manifest}: {e}"))?;
        let dir = dirname(&manifest);
        let is_ms_stl = about["library"].as_str() == Some("microsoft/STL");
        let (src, extra_includes): (String, Vec<String>) = if is_ms_stl {
            let wanted = format!("{name}.ixx");
            let entry = about["module-sources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .find(|s| *s == wanted || stem(s) == name);
            let Some(rel) = entry else {
                bail!("`{}` imports `{name}`, which {manifest} doesn't have", t.name);
            };
            (normalize(&join(dir, rel)), vec![])
        } else {
            let mut modules = about["modules"].as_array().into_iter().flatten();
            let Some(module) = modules.find(|m| m["logical-name"].as_str() == Some(name)) else {
                bail!("`{}` imports `{name}`, which {manifest} doesn't have", t.name);
            };
            let src = normalize(&join(dir, module["source-path"].as_str().unwrap_or_default()));
            let incs = module["local-arguments"]["system-include-directories"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d.as_str())
                .map(|d| normalize(&join(dir, d)))
                .collect();
            (src, incs)
        };
        let mut a = library_args(self.compile_args(t, c, false));
        for d in extra_includes {
            a.extend(["-isystem".to_string(), d]);
        }
        a.push("-Wno-reserved-module-identifier".into());
        if is_ms_stl {
            a.push("-Wno-include-angled-in-module-purview".into());
        }
        let mut needs = String::new();
        if name == "std.compat" {
            let (std, _) = self.std_module(t, c, "std")?;
            a.push(format!("-fmodule-file=std={std}"));
            needs = format!(" | {}", path(&std));
        }
        let folder = format!("kaon-std/{}", &sha1(&format!("{:?} {a:?} {src}", c.cmd))[..12]);
        let src = if is_ms_stl {
            // Clang needs a .cppm extension and <malloc.h> after <intrin.h> for ARM64.
            mkdir(&join(&self.i.build, &folder))?;
            let copy_rel = format!("{folder}/{name}.cppm");
            let copy_abs = join(&self.i.build, &copy_rel);
            let mut text = read(&src)?;
            if text.contains("<intrin.h>") && !text.contains("<malloc.h>") {
                text = text.replace("#include <intrin.h>", "#include <intrin.h>\n#include <malloc.h>");
            }
            write_if_changed(&copy_abs, &text)?;
            copy_rel
        } else {
            src
        };
        // Clang also writes a module next to the object, with the same stem. It must not be the one that is used, which
        // another command writes.
        let (pcm, obj) = (format!("{folder}/{name}.pcm"), format!("{folder}/{name}.cppm.{}", c.object_suffix()));
        if self.outputs.insert(obj.clone()) {
            mkdir(&join(&self.i.build, &folder))?;
            let (rule, src) = (self.rule(t, c.lang), path(&src));
            a.extend(["-x".into(), "c++-module".into()]);
            let args = escape(&command(&a));
            write!(
                self.out,
                "build {}: {rule}_BMI {src}{needs}\n  ARGS = {args} --precompile\n\n\
                 build {}: {rule}_COMPILER {src}{needs}\n  ARGS = {args}\n\n",
                path(&pcm),
                path(&obj)
            )
            .unwrap();
        }
        Ok((pcm, obj))
    }

    /// The objects of the C++ library's modules that a program or shared library needs, for itself and for the static
    /// libraries in it. These don't have them, as each may only be there once.
    fn std_objects_of(&self, t: &Target) -> Vec<String> {
        fn add(b: &Backend, t: &Target, out: &mut Vec<(String, String)>) {
            for o in b.std_objects.get(&(t as *const Target)).into_iter().flatten() {
                if !out.iter().any(|(name, _)| *name == o.0) {
                    out.push(o.clone());
                }
            }
            for l in t.link_with.iter().chain(&t.link_whole).filter(|l| l.kind == Kind::Static) {
                add(b, l, out);
            }
        }
        let mut out = Vec::new();
        add(self, t, &mut out);
        out.into_iter().map(|(_, o)| o).collect()
    }

    /// Writes the debug symbols of a program or shared library to files next to it (`b_symbols`).
    fn symbols(&mut self, t: &Target, out: &str) -> R<()> {
        let machine = self.i.machine_of(t);
        let mac = machine.darwin();
        let all = if self.for_build(t) { &self.i.native_compilers } else { &self.i.compilers };
        // With Microsoft's ABI, the linker has already written a .pdb.
        if self.opt(t, "b_symbols") != "true" || self.opt(t, "debug") != "true" || all.values().any(|c| c.msvc()) {
            return Ok(());
        }
        let find = |name: &str| {
            let own = all.values().find_map(|c| crate::xclang::tool_for(&c.link_cmd[0], name));
            own.or_else(|| which(name)).ok_or(format!("b_symbols needs {name}, which comes with xclang"))
        };
        let gsymutil = find("llvm-gsymutil")?;
        let mut from = out.to_string();
        let mut edges = Vec::new();
        if mac {
            let bundle = format!("{out}.dSYM");
            // Apple's tools can't read what the other linker of dsymutil writes.
            let cmd = vec![find("dsymutil")?, "--linker".into(), "classic".into(), out.into(), "-o".into(), bundle.clone()];
            let file = format!("{bundle}/Contents/Resources/DWARF/{}", basename(out));
            edges.push((file.clone(), out.to_string(), cmd));
            from = file;
        }
        let gsym = format!("{out}.gsym");
        let cmd = [&gsymutil, "--convert", &from, "--out-file", &gsym, "--num-threads=1", "--quiet"];
        let cmd = cmd.iter().map(|a| a.to_string()).collect();
        edges.push((gsym, from, cmd));
        for (to, from, cmd) in edges {
            write!(
                self.out,
                "build {}: CUSTOM_COMMAND {}\n  COMMAND = {}\n  DESC = Writing debug symbols {}\n\n",
                path(&to),
                path(&from),
                escape(&command(&cmd)),
                escape(&to)
            )
            .unwrap();
            if t.build_by_default {
                self.all.push(to);
            }
        }
        Ok(())
    }

    /// PGO phase and path for a target: `("generate", dir)` or `("use", merged.profdata)`.
    pub(super) fn pgo_info(&self, t: &Target) -> Option<(&'static str, String)> {
        if self.for_build(t) {
            return None;
        }
        let mode = self.opt(t, "b_pgo");
        if mode == "off" || mode.is_empty() {
            return None;
        }
        let m = self.i.machine_of(t);
        let dir = crate::pgo::pgo_dir(
            &self.i.build,
            &self.i.opts.text("b_target"),
            &m.system,
            &m.cpu_family,
            &self.opt(t, "b_pgo_dir"),
        );
        if mode == "generate" {
            Some(("generate", dir))
        } else {
            Some(("use", crate::pgo::merged_path(&dir)))
        }
    }

    fn compile_args(&self, t: &Target, c: &Compiler, with_pch: bool) -> Vec<String> {
        let i = self.i;
        let mut a = ArgList::default();
        let (win, mac) = (i.machine_of(t).windows(), i.machine_of(t).darwin());
        // What the options ask for.
        a.add(self.lto(t, c));
        a.add([format!("-fdiagnostics-color={}", self.opt(t, "b_colorout"))]);
        let sanitize = self.opt(t, "b_sanitize");
        if !sanitize.is_empty() && sanitize != "none" {
            a.add([format!("-fsanitize={sanitize}"), "-fno-omit-frame-pointer".into()]);
        }
        if let Some((include, _)) = self.asan_library(t, c) {
            a.add(["-isystem".to_string(), include]);
        }
        if !self.for_build(t)
            && c.lang.ends_with("pp")
            && let Some(rt) = &self.built_runtime
        {
            a.add(["-nostdinc++"]);
            for inc in &rt.include_dirs {
                a.add(["-isystem".to_string(), inc.clone()]);
            }
            let h = self.opt(t, "b_libcxx_hardening");
            let mode = match h.as_str() {
                "fast" => "_LIBCPP_HARDENING_MODE_FAST",
                "extensive" => "_LIBCPP_HARDENING_MODE_EXTENSIVE",
                "debug" => "_LIBCPP_HARDENING_MODE_DEBUG",
                _ => "_LIBCPP_HARDENING_MODE_NONE",
            };
            a.add([format!("-D_LIBCPP_HARDENING_MODE={mode}")]);
        }
        if c.id == "clang"
            && let Some((phase, p)) = self.pgo_info(t)
        {
            if phase == "generate" {
                a.add([format!("-fprofile-generate={p}")]);
            } else {
                a.add([
                    format!("-fprofile-use={p}"),
                    "-Wno-profile-instr-out-of-date".into(),
                    "-Wno-profile-instr-unprofiled".into(),
                ]);
            }
        }
        let ndebug = match self.opt(t, "b_ndebug").as_str() {
            "true" => true,
            "if-release" => matches!(i.opts.text("buildtype").as_str(), "release" | "plain"),
            _ => false,
        };
        if ndebug {
            a.add(["-DNDEBUG"]);
        } else if c.lang.ends_with("pp") && (self.for_build(t) || self.built_runtime.is_none()) {
            let known = ["_GLIBCXX_ASSERTIONS", "_LIBCPP_HARDENING_MODE", "_LIBCPP_ENABLE_ASSERTIONS"];
            if !known.iter().any(|d| c.defines.contains_key(*d)) {
                a.add([if c.libstdcxx {
                    "-D_GLIBCXX_ASSERTIONS=1"
                } else {
                    "-D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_FAST"
                }]);
            }
        }
        if with_pch && let Some(h) = t.pch.get(c.lang) {
            let pch = format!("{}/{}", t.private_dir(), basename(h));
            if c.id == "clang" {
                if c.lang.ends_with("pp") && version_ok(&c.version, ">=11") {
                    a.add(["-fpch-instantiate-templates"]);
                }
                a.add(["-include-pch".to_string(), pch + ".pch"]);
            } else {
                a.add(["-Winvalid-pch".to_string(), "-include".into(), pch]);
            }
        }
        if !mac {
            a.add(["-D_FILE_OFFSET_BITS=64"]);
        }
        a.add(c.warning_args(&self.opt(t, "warning_level")));
        if self.opt(t, "werror") == "true" {
            a.add(["-Werror"]);
        }
        if c.lang.ends_with("pp") {
            if self.opt(t, "cpp_eh") == "none" {
                a.add(["-fno-exceptions"]);
            }
            if self.opt(t, "cpp_rtti") == "false" {
                a.add(["-fno-rtti"]);
            }
        }
        // Objective-C has the standard of the C language it's based on, unless it has its own.
        let own = self.opt(t, &format!("{}_std", c.lang));
        let base = match c.lang {
            "objc" => self.opt(t, "c_std"),
            "objcpp" => self.opt(t, "cpp_std"),
            _ => own.clone(),
        };
        let std = if own == "none" { base } else { own };
        if std != "none" && !std.is_empty() {
            // Several may be given, from the one wanted to one that works.
            a.add([format!("-std={}", std.split(',').next().unwrap())]);
        }
        match self.opt(t, "optimization").as_str() {
            "plain" => {}
            "s" if c.id == "clang" => a.add(["-Oz"]),
            o => a.add([format!("-O{o}")]),
        }
        if self.opt(t, "debug") == "true" {
            a.add(["-g"]);
        }
        let empty = vec![];
        a.add(i.project_args.get(&(t.subproject.clone(), c.lang, t.native)).unwrap_or(&empty));
        a.add(i.global_args.get(&(c.lang, t.native)).unwrap_or(&empty));
        if !self.for_build(t) {
            a.add(i.opts.list(&format!("{}_args", c.lang)));
        }
        let pic = match t.kind {
            Kind::Shared | Kind::Module => true,
            Kind::Static => t.pic.unwrap_or(self.opt(t, "b_staticpic") == "true"),
            Kind::Executable => false,
        };
        if pic && !win && !mac {
            a.add(["-fPIC"]);
        } else if t.pie.unwrap_or(self.opt(t, "b_pie") == "true") && matches!(t.kind, Kind::Static | Kind::Executable) {
            a.add(["-fPIE"]);
        }
        for d in t.deps.iter().rev() {
            a.add(&d.compile_args);
        }
        // Include folders, from the last to the first, as each goes in front.
        for inc in t.include_dirs.iter().rev() {
            self.include_args(inc, &mut a);
        }
        for inc in &t.embed_dirs {
            for d in &inc.dirs {
                a.add([format!("--embed-dir={}", normalize(&join(&i.to_src, &join(&inc.curdir, d))))]);
            }
        }
        // A backslash in a define is meant for the program, not for the C string that it's in.
        let own = t.args.get(c.lang).unwrap_or(&empty);
        a.add(own.iter().map(|a| if a.starts_with("-D") { a.replace('\\', "\\\\") } else { a.clone() }));
        if t.implicit_include {
            let dir = |p: String| if p.is_empty() { "-I.".to_string() } else { format!("-I{p}") };
            a.add([dir(normalize(&join(&i.to_src, &t.subdir)))]);
            a.add([dir(t.subdir.clone())]);
        }
        a.add([format!("-I{}", t.private_dir())]);
        a.finish()
    }

    /// The name of the object of a source file, without folders.
    fn object_name(&self, t: &Target, f: &File, suffix: &str) -> String {
        let name = if f.built {
            let base = join(&self.i.build, &t.private_dir());
            let rel = relative(&join(&self.i.build, &f.path), &base).unwrap_or(f.path.clone());
            format!("kaon-generated_{rel}")
        } else {
            let p = join(&self.i.src, &f.path);
            relative(&p, &join(&self.i.src, &t.subdir)).filter(|_| !is_abs(&f.path)).unwrap_or(normalize(&p))
        };
        // Folder names can make this too long for Windows.
        let parts: Vec<&str> = name.split('/').collect();
        let short = parts[parts.len().saturating_sub(5)..].join("/");
        let name = if name.len() > short.len() + 41 { format!("{}_{short}", sha1(&name)) } else { name };
        format!("{}.{suffix}", name.replace(['/', '\\', ':'], "_"))
    }

    fn push_compile_db(&mut self, full: &str, src: &str, obj: &str) {
        if self.compile_db_count > 0 {
            self.compile_db.push_str(",\n");
        } else {
            self.compile_db.push('\n');
        }
        self.compile_db_count += 1;
        self.compile_db.push_str("  {\n    \"directory\": ");
        json::write_escaped_str(&self.i.build, &mut self.compile_db);
        self.compile_db.push_str(",\n    \"command\": ");
        json::write_escaped_str(full, &mut self.compile_db);
        self.compile_db.push_str(",\n    \"file\": ");
        json::write_escaped_str(src, &mut self.compile_db);
        self.compile_db.push_str(",\n    \"output\": ");
        json::write_escaped_str(obj, &mut self.compile_db);
        self.compile_db.push_str("\n  }");
    }

    /// Materializes `generator().process(...)` outputs into `<target>.p/`.
    fn materialize_generators(
        &mut self,
        t: &Target,
        kaon: &str,
        headers: &mut Vec<String>,
        files: &mut Vec<File>,
        objects: &mut Vec<String>,
        libraries: &mut Vec<String>,
    ) -> R<()> {
        let i = self.i;
        for gl in &t.generated_lists {
            let g = &gl.generator;
            let mut extra_deps = Vec::new();
            for d in &g.depends {
                extra_deps.extend(self.outputs_of(d)?);
            }
            let mut base_cmd: Vec<String> = Vec::new();
            match &g.exe {
                Value::Program(p) => {
                    base_cmd.extend(p.cmd.iter().cloned());
                    if let Some(first) = base_cmd.first_mut()
                        && basename(first).eq_ignore_ascii_case("cmd.exe")
                    {
                        *first = program_path(first);
                    }
                    extra_deps.extend(self.outputs_of(&g.exe)?);
                }
                v => {
                    let outs = self.outputs_of(v)?;
                    extra_deps.extend(outs.iter().cloned());
                    if let Some(f) = outs.first() {
                        base_cmd.push(join(&i.build, f));
                    }
                }
            }
            for input_v in &gl.inputs {
                for input in self.outputs_of(input_v)? {
                    let plain = basename(&input);
                    let base = stem(&input);
                    let mut out_dir = t.private_dir();
                    if let Some(from) = &gl.preserve_path_from {
                        let abs_in = normalize(&join(&i.build, &input));
                        let abs_from = normalize(&slashes(from));
                        if let Some(rel) = relative(&abs_in, &abs_from) {
                            let rel_dir = dirname(&rel);
                            if !rel_dir.is_empty() && !rel_dir.starts_with("..") {
                                out_dir = join(&out_dir, rel_dir);
                                mkdir(&join(&i.build, &out_dir))?;
                            }
                        }
                    }
                    let outputs: Vec<String> = g
                        .outputs
                        .iter()
                        .map(|o| join(&out_dir, &o.replace("@BASENAME@", base).replace("@PLAINNAME@", plain)))
                        .collect();
                    let depfile = g.depfile.as_ref().map(|d| {
                        join(&out_dir, &d.replace("@BASENAME@", base).replace("@PLAINNAME@", plain))
                    });
                    let mut cmd = base_cmd.clone();
                    let src_dir = normalize(&join(&i.to_src, &gl.subdir));
                    for arg in &g.arguments {
                        if arg == "@EXTRA_ARGS@" {
                            cmd.extend(gl.extra_args.iter().cloned());
                            continue;
                        }
                        if arg == "@OUTPUT@" {
                            cmd.extend(outputs.iter().cloned());
                            continue;
                        }
                        let mut s = arg
                            .replace("@INPUT@", &input)
                            .replace("@PLAINNAME@", plain)
                            .replace("@BASENAME@", base)
                            .replace("@BUILD_DIR@", &out_dir)
                            .replace("@CURRENT_SOURCE_DIR@", &src_dir)
                            .replace("@SOURCE_DIR@", &i.to_src);
                        if outputs.len() == 1 {
                            s = s.replace("@OUTPUT@", &outputs[0]);
                        }
                        for (idx, o) in outputs.iter().enumerate() {
                            s = s.replace(&format!("@OUTPUT{idx}@"), o);
                        }
                        if let Some(d) = &depfile {
                            s = s.replace("@DEPFILE@", d);
                        }
                        cmd.push(s);
                    }
                    if g.capture || !gl.env.is_empty() {
                        let capture = g.capture.then(|| outputs[0].clone());
                        cmd = wrap(kaon, &gl.env, capture, None, cmd);
                    }
                    let mut deps = extra_deps.clone();
                    let mut seen = HashSet::new();
                    seen.insert(input.clone());
                    deps.retain(|d| seen.insert(d.clone()));
                    let deps_str = if deps.is_empty() { String::new() } else { format!(" |{}", paths(&deps)) };
                    let rule = if depfile.is_some() { "CUSTOM_COMMAND_DEP" } else { "CUSTOM_COMMAND" };
                    let desc = format!("Generating {} for {}", outputs[0], t.name);
                    write!(
                        self.out,
                        "build{}: {rule} {}{deps_str}\n  COMMAND = {}\n  DESC = {}\n",
                        paths(&outputs),
                        path(&input),
                        escape(&command(&cmd)),
                        escape(&desc)
                    )
                    .unwrap();
                    if let Some(d) = &depfile {
                        writeln!(self.out, "  DEPFILE = {}", escape(d)).unwrap();
                    }
                    self.out.push('\n');
                    for o in outputs {
                        if lang_of(&o).is_some() {
                            files.push(File { built: true, path: o });
                        } else if is_object(&o) {
                            objects.push(o);
                        } else if is_library(&o) {
                            libraries.push(o);
                        } else if !headers.contains(&o) {
                            headers.push(o);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Groups C/C++/ObjC sources into unity translation units when `unity` is active for this target.
    /// In `smart` mode, git-dirty files stay standalone for instant incremental rebuilds while cold
    /// files are LPT bin-packed by historical `.kaon_log` compile durations.
    fn apply_unity(&self, t: &Target, files: Vec<File>, module_files: &HashSet<String>) -> R<Vec<File>> {
        if t.rust.is_some() {
            return Ok(files);
        }
        let mode = self.opt(t, "unity");
        let is_smart = mode == "smart";
        let enabled = mode == "on" || is_smart || (mode == "subprojects" && !t.subproject.is_empty());
        if !enabled {
            return Ok(files);
        }
        let chunk_size: usize = self.opt(t, "unity_size").parse().unwrap_or(4).max(1);
        let dirty_set: HashSet<String> = if is_smart { git_dirty_files(&self.i.src).unwrap_or_default() } else { HashSet::new() };
        let build_log = if is_smart { crate::exec::load_build_log(&self.i.build) } else { HashMap::new() };

        let mut by_lang: Vec<(&'static str, Vec<File>)> = Vec::new();
        let mut passthrough: Vec<File> = Vec::new();
        for f in files {
            // Never fold C++20/23 module units or actively edited (smart mode) files into unity blobs.
            let full = self.i.full_path(&f);
            if module_files.contains(&f.path) || (is_smart && dirty_set.contains(&normalize(&slashes(&full)))) {
                passthrough.push(f);
                continue;
            }
            match lang_of(&f.path) {
                Some(l @ ("c" | "cpp" | "objc" | "objcpp")) => {
                    if let Some((_, list)) = by_lang.iter_mut().find(|(k, _)| *k == l) {
                        list.push(f);
                    } else {
                        by_lang.push((l, vec![f]));
                    }
                }
                _ => passthrough.push(f),
            }
        }
        let unity_dir = format!("{}/unity", t.private_dir());
        let mut out = passthrough;
        let mut idx = 0usize;
        for (lang, list) in by_lang {
            if list.len() <= 1 {
                out.extend(list);
                continue;
            }
            let ext = match lang {
                "c" => "c",
                "cpp" => "cpp",
                "objc" => "m",
                _ => "mm",
            };
            mkdir(&join(&self.i.build, &unity_dir))?;
            let buckets: Vec<Vec<File>> = if is_smart {
                // Cost-balanced Longest-Processing-Time-First (LPT) bin packing.
                let n_bins = list.len().div_ceil(chunk_size);
                let mut weighted: Vec<(u64, File)> = list
                    .into_iter()
                    .map(|f| {
                        let base = basename(&f.path);
                        let ms = build_log
                            .iter()
                            .find(|(k, _)| k.contains(base))
                            .map(|(_, v)| v.duration_ms().max(10))
                            .unwrap_or_else(|| {
                                std::fs::metadata(self.i.full_path(&f)).map_or(50, |m| (m.len() / 256).max(10))
                            });
                        (ms, f)
                    })
                    .collect();
                weighted.sort_by(|a, b| b.0.cmp(&a.0));
                let mut bins: Vec<(u64, Vec<File>)> = (0..n_bins).map(|_| (0, Vec::new())).collect();
                for (cost, f) in weighted {
                    if let Some(best) = bins.iter_mut().filter(|(_, v)| v.len() < chunk_size).min_by_key(|(c, _)| *c) {
                        best.0 += cost;
                        best.1.push(f);
                    }
                }
                bins.into_iter().map(|(_, v)| v).filter(|v| !v.is_empty()).collect()
            } else {
                list.chunks(chunk_size).map(|c| c.to_vec()).collect()
            };

            for chunk in buckets {
                if chunk.len() == 1 {
                    out.push(chunk[0].clone());
                    continue;
                }
                let rel = format!("{unity_dir}/{}-unity{idx}.{ext}", t.name);
                idx += 1;
                let mut body = String::from("/* Generated by Kaon unity build. */\n");
                for src in &chunk {
                    let full = self.i.full_path(src);
                    writeln!(body, "#include \"{}\"", full.replace('\\', "/")).unwrap();
                }
                write_if_changed(&join(&self.i.build, &rel), &body)?;
                out.push(File { built: true, path: rel });
            }
        }
        Ok(out)
    }

    fn build_target(&mut self, t: &Rc<Target>, kaon: &str) -> R<()> {
        mkdir(&join(&self.i.build, &t.private_dir()))?;
        let mut headers = self.header_deps(t);
        let compilers = if self.for_build(t) { &self.i.native_compilers } else { &self.i.compilers };
        let suffix = compilers.values().next().map_or("o", |c| c.object_suffix());
        let mut objects = Vec::new();
        // For each language, the name of the variable with its arguments, and these as a command line.
        let mut args: HashMap<&'static str, (String, String)> = HashMap::new();
        let use_pch = !t.pch.is_empty() && self.opt(t, "b_pch") == "true";
        let mut langs: Vec<&'static str> = Vec::new();

        let mut files: Vec<File> = Vec::new();
        let mut libraries = Vec::new();
        self.materialize_generators(t, kaon, &mut headers, &mut files, &mut objects, &mut libraries)?;
        // What all sources of the target need is written once, as this is most of the file for large projects.
        let order = if headers.len() > 1 {
            let all = path(&format!("{}/headers", t.private_dir()));
            write!(self.out, "build {all}: phony{}\n\n", paths(headers.iter())).unwrap();
            format!(" || {all}")
        } else if let Some(h) = headers.first() {
            format!(" || {}", path(h))
        } else {
            String::new()
        };
        for (c, only) in &t.generated {
            for i in (0..c.outputs.len()).filter(|i| only.is_none_or(|o| o == *i)) {
                let o = c.output(i);
                if lang_of(&o).is_some() {
                    files.push(File { built: true, path: o });
                } else if is_object(&o) {
                    objects.push(o);
                } else if is_library(&o) {
                    libraries.push(o);
                }
            }
        }
        objects.extend(t.objects.iter().map(|o| self.i.from_build(o)));
        let mut extracted_std = Vec::new();
        for (o, all) in &t.extracted {
            if o.rust.is_some() {
                bail!("`{}` can't use the objects of `{}`, as that is a Rust target", t.name, o.name);
            }
            // What a target compiles itself is in its own folder.
            let own = o.private_dir() + "/";
            objects.extend(self.all_objects(o)?.into_iter().filter(|f| *all || f.starts_with(&own)));
            extracted_std.extend(self.std_objects.get(&Rc::as_ptr(o)).into_iter().flatten().cloned());
        }
        if t.kind == Kind::Static && t.rust.is_none() {
            // An archive can't have archives in it, so it gets their objects.
            for l in &t.link_whole {
                objects.extend(self.all_objects(l)?);
            }
        }
        files.extend(t.sources.iter().cloned());
        // Scan C++20/23 module units when present.
        let cpp_pairs: Vec<(String, String)> = files
            .iter()
            .filter(|f| lang_of(&f.path) == Some("cpp") && !f.built)
            .map(|f| (f.path.clone(), self.i.full_path(f)))
            .collect();
        let own_modules = cpp_pairs.iter().any(|(k, _)| crate::cpp_modules::is_module_interface_ext(k));
        let mut mod_graph = crate::cpp_modules::ModuleGraph::default();
        let mut bmi_by_mod: HashMap<String, String> = HashMap::new();
        if own_modules || !cpp_pairs.is_empty() && has_modules(&self.opt(t, "cpp_std")) {
            let found = crate::cpp_modules::analyze_target_modules(&cpp_pairs)
                .map_err(|e| crate::interp::Error { msg: e, at: None })?;
            let imports = |name: &str| {
                !found.providers.contains_key(name) && found.scans.values().any(|s| s.requires.iter().any(|r| r == name))
            };
            let library: Vec<&str> = if imports("std.compat") {
                vec!["std", "std.compat"]
            } else if imports("std") {
                vec!["std"]
            } else {
                vec![]
            };
            if own_modules || !library.is_empty() {
                self.module_sources.extend(cpp_pairs.iter().map(|(_, full)| full.clone()));
                mod_graph = found;
            }
            let c = self.compiler(t, "cpp", &t.name)?;
            if c.id == "clang" {
                let mut objects = Vec::new();
                for name in &library {
                    let (pcm, obj) = self.std_module(t, &c, name)?;
                    bmi_by_mod.insert(name.to_string(), pcm);
                    objects.push((name.to_string(), obj));
                }
                if library.len() > 1 {
                    // Clang wants to be told about both.
                    let scan = crate::cpp_modules::ModuleScan { requires: vec!["std".into()], ..Default::default() };
                    mod_graph.providers.insert("std.compat".into(), "std.compat".into());
                    mod_graph.scans.insert("std.compat".into(), scan);
                }
                self.std_objects.insert(Rc::as_ptr(t), objects);
            }
        }
        if !extracted_std.is_empty() {
            self.std_objects.entry(Rc::as_ptr(t)).or_default().extend(extracted_std);
        }
        let module_files: HashSet<String> = mod_graph.scans.keys().cloned().collect();
        files = self.apply_unity(t, files, &module_files)?;
        let mut pch_done = HashSet::new();
        // Precompile C++20/23 module interfaces into BMIs (`.pcm`) in topological order.
        if !mod_graph.topo_interfaces.is_empty() {
            for iface_key in &mod_graph.topo_interfaces {
                if let Some(f) = files.iter().find(|f| &f.path == iface_key) {
                    let c = self.compiler(t, "cpp", &f.path)?;
                    let Some(mod_name) = mod_graph.scans.get(iface_key).and_then(|s| s.provides.as_ref()) else { continue };
                    let safe = mod_name.replace([':', '.'], "_");
                    let pcm = format!("{}/{safe}.pcm", t.private_dir());
                    let mut a = self.compile_args(t, &c, false);
                    if c.id == "clang" {
                        a.extend(["-x".into(), "c++-module".into(), "--precompile".into()]);
                    }
                    let (flags, imp_pcms) = module_inputs(&mod_graph, &bmi_by_mod, iface_key, c.id == "clang");
                    a.extend(flags);
                    let src = self.i.from_build(f);
                    let imp = if imp_pcms.is_empty() { String::new() } else { format!(" |{}", paths(imp_pcms.iter())) };
                    let rule = self.rule(t, c.lang);
                    write!(
                        self.out,
                        "build {}: {rule}_BMI {}{imp}{order}\n  ARGS = {}\n\n",
                        path(&pcm),
                        path(&src),
                        escape(&command(&a))
                    )
                    .unwrap();
                    bmi_by_mod.insert(mod_name.clone(), pcm);
                }
            }
        }
        for f in &files {
            let Some(lang) = lang_of(&f.path).filter(|l| *l != "rust") else { continue };
            let c = self.compiler(t, lang, &f.path)?;
            if !args.contains_key(lang) {
                let text = command(&self.compile_args(t, &c, use_pch && lang != "asm"));
                self.variables += 1;
                let name = format!("args{}", self.variables);
                write!(self.out, "{name} = {}\n\n", escape(&text)).unwrap();
                args.insert(lang, (name, format!("{} {text}", command(&c.cmd))));
                langs.push(c.lang);
            }
            let mut extra_imps: Vec<String> = Vec::new();
            let mut extra_flags: Vec<String> = Vec::new();
            if use_pch && lang != "asm" && let Some(h) = t.pch.get(c.lang) {
                let out = format!("{}/{}.{}", t.private_dir(), basename(h), if c.id == "clang" { "pch" } else { "gch" });
                if pch_done.insert(c.lang) {
                    let mut a = self.compile_args(t, &c, false);
                    let header = if c.lang == "cpp" { "c++-header" } else { "c-header" };
                    a.extend(["-x".to_string(), header.into()]);
                    if c.id == "clang" {
                        // Clang would refuse it once a header has another time, also an older one, and only newer ones make it
                        // again. And a compiler cache would never have the same file again.
                        a.extend(["-Xclang".to_string(), "-fno-pch-timestamp".into()]);
                    }
                    let src = path(&join(&self.i.to_src, h));
                    let a = escape(&command(&a));
                    let rule = self.rule(t, c.lang);
                    write!(self.out, "build {}: {rule}_PCH {src}{order}\n  ARGS = {a}\n\n", path(&out)).unwrap();
                }
                extra_imps.push(out);
            }
            let (flags, pcms) = module_inputs(&mod_graph, &bmi_by_mod, &f.path, c.id == "clang");
            extra_flags.extend(flags);
            extra_imps.extend(pcms);
            if c.id == "clang"
                && let Some(("use", merged)) = self.pgo_info(t)
            {
                extra_imps.push(merged);
            }
            let deps = if extra_imps.is_empty() { String::new() } else { format!(" |{}", paths(extra_imps.iter())) };
            let src = self.i.from_build(f);
            let obj = format!("{}/{}", t.private_dir(), self.object_name(t, f, suffix));
            if !self.outputs.insert(obj.clone()) {
                bail!("`{}` is compiled twice in the target `{}`", f.path, t.name);
            }
            let (name, start) = &args[lang];
            let rule = self.rule(t, c.lang);
            let extra_arg_str = if extra_flags.is_empty() {
                String::new()
            } else {
                format!(" {}", escape(&command(&extra_flags)))
            };
            write!(
                self.out,
                "build {}: {rule}_COMPILER {}{deps}{order}\n  ARGS = ${name}{extra_arg_str}\n\n",
                path(&obj),
                path(&src)
            )
            .unwrap();
            let (o, dep) = (quote(&obj), quote(&format!("{obj}.d")));
            let full = format!("{start}{extra_arg_str} -MD -MQ {o} -MF {dep} -o {o} -c {}", quote(&src));
            self.push_compile_db(&full, &src, &obj);
            objects.push(obj);
        }
        // The same object may come from several others.
        let mut seen = HashSet::new();
        objects.retain(|o| seen.insert(o.clone()));
        self.objects.insert(Rc::as_ptr(t), Rc::new(objects.clone()));

        let out = t.output();
        if t.build_by_default {
            self.all.push(out.clone());
        }
        if t.rust.is_some() {
            // The first source is the one that has the others as modules, so one that is listed comes before generated ones.
            let mut sources: Vec<&File> = files.iter().filter(|f| lang_of(&f.path) == Some("rust")).collect();
            sources.sort_by_key(|f| f.built && t.sources.iter().any(|s| lang_of(&s.path) == Some("rust") && s != *f));
            let sources: Vec<String> = sources.into_iter().map(|f| self.i.from_build(f)).collect();
            objects.extend(libraries);
            self.rust_target(t, &sources, &objects, &order)?;
            return if t.kind == Kind::Static { Ok(()) } else { self.symbols(t, &out) };
        }
        if t.kind == Kind::Static {
            let long = paths(&objects).len() > MAX_COMMAND;
            let rule = if long { "STATIC_LINKER_RSP" } else { "STATIC_LINKER" };
            write!(self.out, "build {}: {rule}{}\n\n", path(&out), paths(&objects)).unwrap();
            self.archives.push((out, objects));
            return Ok(());
        }
        for o in self.std_objects_of(t) {
            if !objects.contains(&o) {
                objects.push(o);
            }
        }
        self.link(t, &out, &objects, &libraries, &langs)?;
        self.symbols(t, &out)
    }

    /// The file to link with for using a library. On Windows, shared ones have another for this.
    fn link_file(&self, l: &Target) -> String {
        if !self.i.machine.windows() || !matches!(l.kind, Kind::Shared | Kind::Module) {
            return l.output();
        }
        match (&l.rust, &self.i.rust) {
            (Some(_), Some(r)) if r.msvc() => l.output() + ".lib",
            // rustc chooses this name.
            (Some(_), _) => join(&l.subdir, &format!("lib{}.dll.a", stem(&l.filename))),
            _ => l.output() + ".a",
        }
    }

    /// The objects of a library and of those that are part of it as a whole.
    fn all_objects(&self, t: &Rc<Target>) -> R<Vec<String>> {
        match self.objects.get(&Rc::as_ptr(t)) {
            Some(o) => Ok(o.to_vec()),
            None => bail!("`{}` is used before it's defined", t.name),
        }
    }

    fn link(&mut self, t: &Rc<Target>, out: &str, objects: &[String], libs: &[String], langs: &[&str]) -> R<()> {
        let i = self.i;
        let mut targets = Vec::new();
        collect_libraries(t, &mut targets);
        // Only Rust knows the format of its own libraries. Those in between have been checked.
        let rust = targets.iter().chain(&t.link_whole).any(|l| l.rust.as_ref().is_some_and(|r| r.crate_type == "staticlib"));
        targets.retain(|l| !l.rust_abi());
        let lang = if langs.iter().any(|l| l.ends_with("pp")) || has_cpp(i, t) {
            ["objcpp", "cpp"].into_iter().find(|l| langs.contains(l)).unwrap_or("cpp")
        } else {
            langs.first().copied().unwrap_or("c")
        };
        let lang = if i.compilers.contains_key(lang) { lang } else { *i.compilers.keys().next().unwrap_or(&"c") };
        let c = self.compiler(t, lang, out)?;
        let machine = i.machine_of(t);
        let (win, mac) = (machine.windows(), machine.darwin());

        let mut a = ArgList::default();
        let msvc = c.msvc();
        let lto = self.lto(t, &c);
        a.add(lto);
        if lto == Some("-flto=thin") && c.xclang() {
            // What didn't change isn't optimized again.
            let flag = if mac {
                "-Wl,-cache_path_lto,"
            } else if msvc {
                "-Wl,-lldltocache:"
            } else {
                "-Wl,--thinlto-cache-dir="
            };
            a.add([format!("{flag}kaon-private/thinlto")]);
        }
        if mac && lto.is_some() && self.opt(t, "b_symbols") == "true" {
            // The debug information stays in the objects, which would be gone after linking.
            a.add([format!("-Wl,-object_path_lto,{}/lto", t.private_dir()), "-Wl,--keep-icf-stabs".into()]);
        }
        if msvc && self.opt(t, "debug") == "true" {
            a.add(["-g"]);
        }
        let sanitize = self.opt(t, "b_sanitize");
        if !sanitize.is_empty() && sanitize != "none" {
            a.add([format!("-fsanitize={sanitize}")]);
        }
        if !self.for_build(t)
            && let Some(rt) = &self.built_runtime
        {
            if !rt.msan_libs.is_empty() {
                a.add(["-fno-sanitize-link-runtime".to_string(), "-Wl,--whole-archive".to_string()]);
                for lib in &rt.msan_libs {
                    a.add([lib.clone()]);
                }
                a.add(["-Wl,--no-whole-archive".to_string(), "-Wl,--export-dynamic".to_string()]);
            }
            if c.lang.ends_with("pp") || langs.iter().any(|l| l.ends_with("pp")) {
                a.add(["-nostdlib++".to_string(), rt.libcxx.clone()]);
                if let Some(ref uw) = rt.libunwind {
                    a.add([uw.clone()]);
                }
            }
        }
        if c.id == "clang"
            && let Some((phase, p)) = self.pgo_info(t)
        {
            a.add([format!("-fprofile-{phase}={p}")]);
        }
        if !mac && self.opt(t, "b_asneeded") == "true" && t.kind != Kind::Module && !win {
            a.add(["-Wl,--as-needed"]);
        }
        if !mac && !win && self.opt(t, "b_lundef") == "true" && t.kind != Kind::Module && machine.system != "freebsd" {
            a.add(["-Wl,--no-undefined"]);
        }
        if !mac && !msvc && self.opt(t, "optimization") == "3" {
            a.add(["-Wl,-O1"]);
        }
        let mut implicit = Vec::new();
        match t.kind {
            Kind::Shared | Kind::Module => {
                a.add([if mac { "-dynamiclib" } else { "-shared" }]);
                if !win && !mac {
                    a.add(["-fPIC".to_string(), format!("-Wl,-soname,{}", t.filename)]);
                } else if mac {
                    a.add([format!("-Wl,-install_name,@rpath/{}", t.filename)]);
                } else {
                    let import = self.link_file(t);
                    a.add([format!("-Wl,{}{import}", if msvc { "-implib:" } else { "--out-implib=" })]);
                    implicit.push(import);
                }
            }
            _ if t.pie.unwrap_or(self.opt(t, "b_pie") == "true") => a.add(["-pie"]),
            _ => {}
        }
        if !t.link_whole.is_empty() {
            let whole: Vec<String> = t.link_whole.iter().map(|l| l.output()).collect();
            if mac {
                a.main.extend(whole.iter().map(|w| format!("-Wl,-force_load,{w}")));
            } else if msvc {
                a.main.extend(whole.iter().map(|w| format!("-Wl,-wholearchive:{w}")));
            } else {
                a.main.push("-Wl,--whole-archive".into());
                a.main.extend(whole);
                a.main.push("-Wl,--no-whole-archive".into());
            }
        }
        let empty = vec![];
        a.add(i.project_link_args.get(&(t.subproject.clone(), c.lang, t.native)).unwrap_or(&empty));
        a.add(i.global_link_args.get(&(c.lang, t.native)).unwrap_or(&empty));
        if !self.for_build(t) {
            a.add(i.opts.list(&format!("{}_link_args", c.lang)));
        }
        let internal: Vec<String> = targets.iter().map(|l| self.link_file(l)).collect();
        // Shared libraries of the build are found next to the program that uses them.
        let mut rpaths: Vec<String> = Vec::new();
        for l in targets.iter().filter(|l| matches!(l.kind, Kind::Shared | Kind::Module) && !win) {
            let rel = relative(&join(&i.build, &l.subdir), &join(&i.build, &t.subdir)).unwrap_or(".".into());
            let r = format!("-Wl,-rpath,{}/{rel}", if mac { "@loader_path" } else { "$ORIGIN" });
            if !rpaths.contains(&r) {
                rpaths.push(r);
            }
        }
        a.add(rpaths);
        a.add(&internal);
        a.add(libs);
        a.add(&t.link_args);
        let mut all_deps = Vec::new();
        external_deps(t, &mut all_deps);
        for d in &all_deps {
            a.add_link(&d.link_args);
        }
        if let Some(r) = i.rust.as_ref().filter(|_| rust) {
            a.add_link(r.native_libs(&join(&i.private, "check"))?);
        }
        if win {
            if t.kind == Kind::Executable {
                a.add([if msvc {
                    format!("-Wl,-subsystem:{}", t.win_subsystem)
                } else {
                    format!("-Wl,--subsystem,{}", t.win_subsystem.replacen(',', ":", 1))
                }]);
            }
            const WINLIBS: &str = "kernel32 user32 gdi32 winspool shell32 ole32 oleaut32 uuid comdlg32 advapi32";
            a.add(WINLIBS.split(' ').map(|l| format!("-l{l}")));
        }
        if let Some((_, Some(lib))) = self.asan_library(t, &c) {
            a.add(["-nostdlib++".to_string(), lib]);
        }
        let mut args = a.finish();
        if !mac && !msvc {
            // Static libraries may need each other.
            let already_grouped = args
                .iter()
                .any(|a| a == "-Wl,--start-group" || a == "--start-group" || a == "-Wl,-(" || a == "-(");
            if !already_grouped {
                let is_lib = |a: &String| {
                    (a.starts_with("-l") || a.starts_with("-Wl,-l") || matches!(ext(a), "a" | "so" | "dll"))
                        && (!a.starts_with('-') || a.starts_with("-l") || a.starts_with("-Wl,-l"))
                };
                if let (Some(mut first), Some(mut last)) = (args.iter().position(is_lib), args.iter().rposition(is_lib))
                    && last > first
                {
                    if first > 0 && args[first - 1] == "-Wl,--whole-archive" {
                        first -= 1;
                    }
                    if last + 1 < args.len() && args[last + 1] == "-Wl,--no-whole-archive" {
                        last += 1;
                    }
                    args.insert(last + 1, "-Wl,--end-group".into());
                    args.insert(first, "-Wl,--start-group".into());
                }
            }
        }

        // The files behind `-l`, so that a change of one links again.
        let mut dep_files = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        for a in &args {
            if let Some(d) = a.strip_prefix("-L") {
                dirs.push(join(&i.build, d));
            }
        }
        dirs.extend(c.lib_dirs.iter().cloned());
        for a in &args {
            if let Some(l) = a.strip_prefix("-l") {
                let key = (l.to_string(), dirs.clone());
                let found = self
                    .lib_cache
                    .borrow_mut()
                    .entry(key)
                    .or_insert_with(|| c.library_files(l, &dirs))
                    .clone();
                dep_files.extend(found);
            } else if is_abs(a) && is_library(a) && is_file(a) {
                dep_files.push(a.clone());
            }
        }
        dep_files.extend(internal);
        dep_files.extend(t.link_whole.iter().map(|l| l.output()));
        dep_files.extend(libs.iter().cloned());
        for d in &t.link_depends {
            dep_files.extend(self.outputs_of(d)?);
        }
        let mut seen = HashSet::new();
        dep_files.retain(|d| seen.insert(d.clone()));

        let plain = command(&args);
        let long = plain.len() + paths(objects).len() > MAX_COMMAND;
        let (rule, text) = if long { ("LINKER_RSP", rsp(&args)) } else { ("LINKER", plain) };
        let extra = if implicit.is_empty() { String::new() } else { format!(" |{}", paths(&implicit)) };
        write!(
            self.out,
            "build {}{extra}: {}_{rule}{} |{}\n  LINK_ARGS = {}\n\n",
            path(out),
            self.rule(t, c.lang),
            paths(objects),
            paths(&dep_files),
            escape(&text)
        )
        .unwrap();
        Ok(())
    }

    /// The files that a value stands for, from the build folder.
    fn outputs_of(&self, v: &Value) -> R<Vec<String>> {
        Ok(match v {
            Value::File(f) => vec![self.i.from_build(f)],
            Value::Target(t) => vec![t.output()],
            Value::BothLibs(b) => vec![b.shared.output()],
            Value::Custom(c) if c.run_only => vec![c.name.clone()],
            Value::Custom(c) => (0..c.outputs.len()).map(|i| c.output(i)).collect(),
            Value::CustomIndex(c, i) => vec![c.output(*i)],
            Value::Program(p) => p.cmd.iter().filter(|c| is_abs(c)).cloned().collect(),
            v => bail!("{} can't be a dependency of a target", v.type_name()),
        })
    }

    fn custom_target(&mut self, c: &Rc<Custom>, kaon: &str) -> R<()> {
        let i = self.i;
        let mut inputs = Vec::new();
        for v in &c.inputs {
            inputs.extend(self.outputs_of(v)?);
        }
        let outputs: Vec<String> =
            if c.run_only { vec![] } else { (0..c.outputs.len()).map(|n| c.output(n)).collect() };
        let depfile = c.depfile.as_ref().map(|d| join(&c.subdir, d));
        let mut deps: Vec<String> = Vec::new();
        let mut cmd: Vec<String> = Vec::new();
        for (n, v) in c.command.iter().enumerate() {
            match v {
                Value::Str(s) => {
                    let mut s = s.to_string();
                    if s == "@INPUT@" {
                        cmd.extend(inputs.iter().cloned());
                        continue;
                    }
                    if s == "@OUTPUT@" {
                        cmd.extend(outputs.iter().cloned());
                        continue;
                    }
                    if s.contains('@') {
                        for (what, list) in [("INPUT", &inputs), ("OUTPUT", &outputs)] {
                            if s.contains(&format!("@{what}@")) {
                                let [one] = list.as_slice() else {
                                    bail!("`{}`: @{what}@ in a longer argument needs exactly one file", c.name);
                                };
                                s = s.replace(&format!("@{what}@"), one);
                            }
                            for (n, f) in list.iter().enumerate() {
                                s = s.replace(&format!("@{what}{n}@"), f);
                                if what == "INPUT" {
                                    s = s.replace(&format!("@PLAINNAME{n}@"), basename(f));
                                    s = s.replace(&format!("@BASENAME{n}@"), stem(f));
                                }
                            }
                        }
                        if let Some(f) = inputs.first() {
                            s = s.replace("@PLAINNAME@", basename(f)).replace("@BASENAME@", stem(f));
                        }
                        if s.contains("@DEPFILE@") {
                            match &depfile {
                                Some(d) => s = s.replace("@DEPFILE@", d),
                                None => bail!("`{}` uses @DEPFILE@ but has no `depfile`", c.name),
                            }
                        }
                        if s.contains("@PRIVATE_DIR@") {
                            let dir = join(&c.subdir, &format!("{}.p", c.outputs[0]));
                            mkdir(&join(&i.build, &dir))?;
                            s = s.replace("@PRIVATE_DIR@", &dir);
                        }
                        let here = if c.subdir.is_empty() { "." } else { &c.subdir };
                        s = s
                            .replace("@OUTDIR@", here)
                            .replace("@SOURCE_ROOT@", &i.to_src)
                            .replace("@BUILD_ROOT@", ".")
                            .replace("@CURRENT_SOURCE_DIR@", &join(&i.to_src, &c.subdir));
                    }
                    cmd.push(s);
                }
                Value::Program(p) => {
                    let first = cmd.len();
                    cmd.extend(p.cmd.iter().cloned());
                    if basename(&cmd[first]).eq_ignore_ascii_case("cmd.exe") {
                        cmd[first] = program_path(&cmd[first]);
                    }
                    deps.extend(self.outputs_of(v)?);
                }
                v => {
                    let files = self.outputs_of(v)?;
                    deps.extend(files.iter().cloned());
                    // The program itself needs its full path: a relative one is looked for in PATH.
                    match (n, files.first()) {
                        (0, Some(f)) => cmd.push(join(&i.build, f)),
                        _ => cmd.extend(files),
                    }
                }
            }
        }
        for d in &c.depends {
            deps.extend(self.outputs_of(d)?);
        }
        deps.extend(c.depend_files.iter().map(|f| i.from_build(f)));
        if c.always_stale {
            deps.push("PHONY".into());
        }
        let mut seen: HashSet<String> = inputs.iter().cloned().collect();
        deps.retain(|d| seen.insert(d.clone()));
        let deps = if deps.is_empty() { String::new() } else { format!(" |{}", paths(&deps)) };

        if c.run_only {
            // Under another name, as this makes no file, and one could have the name of the target.
            let inner = format!("kaon-internal__{}", c.name);
            if cmd.is_empty() {
                let d = deps.replacen(" |", "", 1).replace(" PHONY", "");
                write!(self.out, "build {}: phony{d}\n\n", path(&c.name)).unwrap();
                return Ok(());
            }
            let mut env = i.script_env();
            env.retain(|(k, _)| k != "MESON_SUBDIR");
            env.push(("MESON_SUBDIR".into(), c.subdir.clone()));
            env.extend(c.env.iter().cloned());
            let cmd = wrap(kaon, &env, None, None, cmd);
            write!(
                self.out,
                "build {}: phony {i}\n\nbuild {i}: CUSTOM_COMMAND{deps}\n  COMMAND = {}\n  DESC = Running {}\n  pool = console\n\n",
                path(&c.name),
                escape(&command(&cmd)),
                escape(&c.name),
                i = path(&inner)
            )
            .unwrap();
            return Ok(());
        }
        if c.capture || c.feed || !c.env.is_empty() {
            let capture = c.capture.then(|| outputs[0].clone());
            let feed = if c.feed { inputs.first().cloned() } else { None };
            cmd = wrap(kaon, &c.env, capture, feed, cmd);
        }
        let desc = if c.description.is_empty() {
            format!("Generating {} with a custom command", join(&c.subdir, &c.name))
        } else {
            c.description.clone()
        };
        let rule = if depfile.is_some() { "CUSTOM_COMMAND_DEP" } else { "CUSTOM_COMMAND" };
        write!(
            self.out,
            "build{}: {rule}{}{deps}\n  COMMAND = {}\n  DESC = {}\n",
            paths(&outputs),
            paths(&inputs),
            escape(&command(&cmd)),
            escape(&desc)
        )
        .unwrap();
        if let Some(d) = &depfile {
            writeln!(self.out, "  DEPFILE = {}", escape(d)).unwrap();
        }
        if !c.depend_env.is_empty() {
            writeln!(self.out, "  env_deps = {}", c.depend_env.join(" ")).unwrap();
        }
        if c.console {
            self.out += "  pool = console\n";
        }
        self.out.push('\n');
        if c.build_by_default {
            self.all.extend(outputs);
        }
        Ok(())
    }

    fn finish(mut self, kaon: &str) -> R<()> {
        let i = self.i;
        // Tests.
        let mut test_deps = Vec::new();
        let mut tests = Vec::new();
        for t in &i.tests {
            let mut cmd: Vec<String> = Vec::new();
            for v in &t.cmd {
                match v {
                    Value::Str(s) => cmd.push(s.to_string()),
                    Value::Program(p) => {
                        if p.cmd.is_empty() {
                            bail!("the program `{}` of the test `{}` wasn't found", p.name, t.name);
                        }
                        cmd.extend(p.cmd.iter().cloned());
                    }
                    Value::File(f) => cmd.push(i.full_path(f)),
                    v => {
                        let files = self.outputs_of(v)?;
                        cmd.extend(files.iter().map(|f| join(&i.build, f)));
                        test_deps.extend(files);
                    }
                }
            }
            let mut env = t.env.clone();
            if WINDOWS && let Value::Target(exe) = &t.cmd[0] {
                // Windows finds libraries by PATH.
                fn shared(t: &Target, build: &str, out: &mut Vec<String>) {
                    for l in t.link_with.iter().chain(&t.link_whole) {
                        let dir = join(build, &l.subdir).replace('/', "\\");
                        if matches!(l.kind, Kind::Shared | Kind::Module) && !out.contains(&dir) {
                            out.push(dir);
                        }
                        shared(l, build, out);
                    }
                }
                let mut dirs = Vec::new();
                shared(exe, &i.build, &mut dirs);
                if let Some(r) = i.rust.as_ref().filter(|_| self.dynamic_std(exe)) {
                    dirs.push(r.lib_dir.replace('/', "\\"));
                }
                // AddressSanitizer is in a shared library, which xclang has next to its compiler.
                if self.opt(exe, "b_sanitize").split(',').any(|s| s.trim() == "address") {
                    let all = if self.for_build(exe) { &i.native_compilers } else { &i.compilers };
                    let c = all.values().find(|c| c.xclang()).and_then(|c| which(&c.link_cmd[0]));
                    dirs.extend(c.map(|c| dirname(&c).replace('/', "\\")));
                }
                if !dirs.is_empty() {
                    let own = env.iter().position(|(k, _)| k.eq_ignore_ascii_case("PATH")).map(|n| env.remove(n).1);
                    dirs.push(own.or(std::env::var("PATH").ok()).unwrap_or_default());
                    env.push(("PATH".into(), dirs.join(";")));
                }
            }
            if let Some(w) = i.binaries.get("exe_wrapper")
                && matches!(&t.cmd[0], Value::Target(t) if !t.native)
            {
                cmd.splice(..0, w.iter().cloned());
            }
            for d in &t.depends {
                test_deps.extend(self.outputs_of(d)?);
            }
            tests.push(json!({
                "name": t.name, "suites": t.suites, "cmd": cmd, "timeout": t.timeout, "should_fail": t.should_fail,
                "parallel": t.parallel, "priority": t.priority, "is_benchmark": t.is_benchmark,
                "env": env.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
                "workdir": if t.workdir.is_empty() { i.build.clone() } else { t.workdir.clone() },
            }));
        }
        let setups: Vec<Json> = i
            .test_setups
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "env": s.env.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
                    "exe_wrapper": s.exe_wrapper,
                    "timeout_multiplier": s.timeout_multiplier,
                    "exclude_suites": s.exclude_suites,
                    "is_default": s.is_default,
                })
            })
            .collect();
        let info = json!({"project": i.project_name, "env": i.script_env(), "tests": tests, "setups": setups});
        write_if_changed(&join(&i.private, "tests.json"), &format!("{info:#}"))?;

        let pgo_path = join(&i.private, "pgo.json");
        let pgo_mode = i.opts.text("b_pgo");
        if pgo_mode != "off" && !pgo_mode.is_empty() {
            let dir = crate::pgo::pgo_dir(
                &i.build,
                &i.opts.text("b_target"),
                &i.machine.system,
                &i.machine.cpu_family,
                &i.opts.text("b_pgo_dir"),
            );
            let merged = crate::pgo::merged_path(&dir);
            let compiler_hint = i.compilers.values().next().map(|c| c.link_cmd[0].as_str()).unwrap_or("");
            if pgo_mode == "generate" {
                mkdir(&dir)?;
            } else if pgo_mode == "use" {
                crate::pgo::merge_if_needed(&dir, (!compiler_hint.is_empty()).then_some(compiler_hint))?;
            }
            let pgo_meta = json!({
                "mode": pgo_mode,
                "dir": dir,
                "merged": merged,
                "compiler": compiler_hint,
                "cross": i.cross,
                "has_exe_wrapper": i.binaries.contains_key("exe_wrapper"),
            });
            write_if_changed(&pgo_path, &format!("{pgo_meta:#}"))?;
        } else {
            let _ = std::fs::remove_file(&pgo_path);
        }

        let mut seen = HashSet::new();
        self.all.retain(|a| seen.insert(a.clone()));
        test_deps.retain(|a| seen.insert(format!("test {a}")));
        let run_kaon = |args: &[&str]| {
            let all: Vec<String> = [kaon].iter().chain(args).map(|s| s.to_string()).collect();
            escape(&command(&all))
        };
        write!(
            self.out,
            "build all: phony{}\n\nbuild kaon-test-prereq: phony{}\n\nbuild test: phony kaon-internal__test\n\n\
             build kaon-internal__test: CUSTOM_COMMAND all kaon-test-prereq PHONY\n  COMMAND = {}\n  \
             DESC = Running all tests\n  pool = console\n\nbuild reconfigure: phony kaon-internal__reconfigure\n\n\
             build kaon-internal__reconfigure: CUSTOM_COMMAND PHONY\n  COMMAND = {}\n  DESC = Configuring again\n  \
             pool = console\n\n",
            paths(&self.all),
            paths(&test_deps),
            run_kaon(&["test", "-C", &i.build, "--no-rebuild"]),
            run_kaon(&["regenerate", &i.build]),
        )
        .unwrap();
        let mut regen: Vec<String> = Vec::new();
        for f in i.regen.iter().chain(&self.module_sources).chain([&kaon.to_string()]) {
            let f = normalize(f);
            let f = relative(&f, &i.build).filter(|_| !is_abs(&i.to_src)).unwrap_or(f);
            if !regen.contains(&f) {
                regen.push(f);
            }
        }
        // A file that is gone doesn't stop the build: it configures again, which reports the problem if it is one.
        write!(
            self.out,
            "build build.shuriken: REGENERATE_BUILD{r}\n  pool = console\n\nbuild{r}: phony\n\ndefault all\n",
            r = paths(&regen)
        )
        .unwrap();

        self.remove_stale_archives()?;
        self.write_rust_project()?;
        crate::introspect::write_metadata(self.i, &self.objects)?;
        if self.compile_db_count > 0 {
            self.compile_db.push_str("\n]\n");
        } else {
            self.compile_db.push_str("]\n");
        }
        write_if_changed(&join(&i.build, "compile_commands.json"), &self.compile_db)?;
        // Always written, as its time stamp says when this was done.
        let p = join(&i.build, "build.shuriken");
        std::fs::write(&p, &self.out).map_err(|e| format!("can't write {p}: {e}"))?;
        Ok(())
    }

    /// On Windows, deletes the static libraries that lose an object, as `ar` would keep it.
    fn remove_stale_archives(&self) -> R<()> {
        let file = join(&self.i.private, "archives.json");
        let old: HashMap<String, Vec<String>> =
            read(&file).ok().and_then(|t| json::from_str(&t).ok()).unwrap_or_default();
        for (lib, objects) in &self.archives {
            let now: HashSet<&String> = objects.iter().collect();
            if WINDOWS && old.get(lib).is_some_and(|o| o.iter().any(|x| !now.contains(x))) {
                let p = join(&self.i.build, lib);
                if is_file(&p) {
                    self.i.log(format!("Removing {lib}: it has objects that are no longer part of it"));
                    std::fs::remove_file(&p).map_err(|e| format!("can't delete {p}: {e}"))?;
                }
            }
        }
        let new: json::Map<String, Json> =
            self.archives.iter().map(|(l, o)| (l.clone(), json!(o))).collect();
        write_if_changed(&file, &Json::Object(new).to_string())?;
        Ok(())
    }
}

/// Of a target's arguments, those that a module of the C++ library has to have too: what changes the language or the
/// code, but not the target's own defines, folders and warnings.
fn library_args(args: Vec<String>) -> Vec<String> {
    const WITH_VALUE: &[&str] = &["-target", "--sysroot", "-isysroot", "-arch", "-Xclang", "-mllvm"];
    const KEPT: &[&str] = &["-std=", "-f", "-m", "-O", "-g", "--target=", "--sysroot=", "-stdlib=", "-pthread", "-D_LIBCPP_"];
    let mut out = Vec::new();
    let mut args = args.into_iter().peekable();
    while let Some(a) = args.next() {
        if WITH_VALUE.contains(&a.as_str()) {
            out.push(a);
            out.extend(args.next());
        } else if a == "-isystem" {
            // Only that of the C++ library for AddressSanitizer.
            out.extend(args.next_if(|d| d.ends_with("/asan/include")).into_iter().flat_map(|d| [a.clone(), d]));
        } else if KEPT.iter().any(|k| a.starts_with(k)) && !a.starts_with("-fmodule") && !a.starts_with("-fprebuilt-module") {
            out.push(a);
        }
    }
    out
}

/// Whether a language standard has modules: C++20 and later.
fn has_modules(std: &str) -> bool {
    let year = std.split(',').next().unwrap_or_default().rsplit('+').next().unwrap_or_default();
    matches!(year, "20" | "2a" | "23" | "2b" | "26" | "2c" | "29" | "2d")
}

/// Libraries of this build to link a target with, each followed by those that it needs.
fn collect_libraries(t: &Rc<Target>, out: &mut Vec<Rc<Target>>) {
    for l in &t.link_with {
        if !out.iter().any(|o| Rc::ptr_eq(o, l)) {
            out.push(l.clone());
            if l.kind == Kind::Static {
                collect_libraries(l, out);
            }
        }
    }
    for l in &t.link_whole {
        collect_libraries(l, out);
    }
}

/// Libraries of the system: the target's, then those of the static libraries in it.
fn external_deps(t: &Target, out: &mut Vec<Rc<Dep>>) {
    for d in &t.deps {
        if !out.iter().any(|o| Rc::ptr_eq(o, d)) {
            out.push(d.clone());
        }
    }
    for l in t.link_with.iter().chain(&t.link_whole).filter(|l| l.kind == Kind::Static) {
        external_deps(l, out);
    }
}

/// Whether there is C++ anywhere in a target, which then needs its compiler for linking.
fn has_cpp(i: &Interp, t: &Target) -> bool {
    let cpp = |f: &str| matches!(lang_of(f), Some("cpp" | "objcpp"));
    t.sources.iter().any(|f| cpp(&f.path))
        || t.generated.iter().any(|(c, _)| c.outputs.iter().any(|o| cpp(o)))
        || t.link_with.iter().chain(&t.link_whole).any(|l| has_cpp(i, l))
}

/// A command that runs another with an environment, or with its input or output in a file.
fn wrap(
    kaon: &str,
    env: &[(String, String)],
    capture: Option<String>,
    feed: Option<String>,
    cmd: Vec<String>,
) -> Vec<String> {
    let mut out = vec![kaon.to_string(), "exec".to_string()];
    for (k, v) in env {
        out.extend(["--env".to_string(), format!("{k}={v}")]);
    }
    if let Some(c) = capture {
        out.extend(["--capture".to_string(), c]);
    }
    if let Some(f) = feed {
        out.extend(["--feed".to_string(), f]);
    }
    out.push("--".into());
    out.extend(cmd);
    out
}

pub fn git(src_dir: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(src_dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("can't run git: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {} failed in {src_dir}: {}", args[0], why.lines().next().unwrap_or_default()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The top of the repository, which the paths that git prints are relative to. `src_dir` may be a folder inside.
fn git_root(src_dir: &str) -> Result<String, String> {
    let up = git(src_dir, &["rev-parse", "--show-cdup"])?;
    Ok(normalize(&slashes(&join(src_dir, up.trim()))))
}

/// The arguments with which a source finds its modules, and the files of these.
fn module_inputs(
    graph: &crate::cpp_modules::ModuleGraph,
    pcms: &HashMap<String, String>,
    source: &str,
    is_clang: bool,
) -> (Vec<String>, Vec<String>) {
    let found: Vec<(String, String)> =
        graph.all_requires(source).into_iter().filter_map(|m| Some((m.clone(), pcms.get(&m)?.clone()))).collect();
    let mut flags: Vec<String> = Vec::new();
    if is_clang && !found.is_empty() {
        flags.extend(found.iter().map(|(m, pcm)| format!("-fmodule-file={m}={pcm}")));
        // The depfile has those that were read.
        flags.push("-fmodule-file-deps".into());
    }
    (flags, found.into_iter().map(|(_, pcm)| pcm).collect())
}

/// Normalized absolute paths of modified and untracked files in the repository that `src_dir` is in.
pub fn git_dirty_files(src_dir: &str) -> Result<HashSet<String>, String> {
    let root = git_root(src_dir)?;
    let mut set = HashSet::new();
    // With -z, names aren't quoted, and what a file was renamed from follows as an entry of its own.
    let out = git(src_dir, &["status", "--porcelain", "-z", "-uall"])?;
    let mut entries = out.split('\0');
    while let Some(e) = entries.next() {
        let (Some(state), Some(path)) = (e.get(..2), e.get(3..)) else { continue };
        set.insert(normalize(&slashes(&join(&root, path))));
        if state.contains(['R', 'C']) && let Some(old) = entries.next() {
            set.insert(normalize(&slashes(&join(&root, old))));
        }
    }
    Ok(set)
}

/// Normalized absolute paths of files that differ from those of a commit.
pub fn git_changed_since(src_dir: &str, commit: &str) -> Result<HashSet<String>, String> {
    let root = git_root(src_dir)?;
    let out = git(src_dir, &["diff", "--name-only", "--no-relative", "-z", commit, "--"])?;
    Ok(out.split('\0').filter(|p| !p.is_empty()).map(|p| normalize(&slashes(&join(&root, p)))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(sets: &[&[&str]]) -> Vec<String> {
        let mut a = ArgList::default();
        for s in sets {
            a.add(s.iter());
        }
        a.finish()
    }

    #[test]
    fn argument_order() {
        // As in the documentation of Meson's CompilerArgs.
        assert_eq!(args(&[&["-Lfoo", "-lbar"], &["-Lpho", "-lbaz"]]), ["-Lpho", "-Lfoo", "-lbar", "-lbaz"]);
        assert_eq!(args(&[&["-DA=1", "-O2"], &["-DB", "-DA=1"]]), ["-O2", "-DB", "-DA=1"]);
        assert_eq!(args(&[&["-Ia", "-Ib"], &["-Ib", "-Ic"]]), ["-Ib", "-Ic", "-Ia"]);
        assert_eq!(args(&[&["-pthread", "x.a", "-pthread"], &["x.a", "-Wl,--a"]]), ["-pthread", "x.a", "-Wl,--a"]);
        assert_eq!(args(&[&["-include", "a"], &["-include", "b"]]), ["-include", "a", "-include", "b"]);
    }

    #[test]
    fn quoting() {
        if WINDOWS {
            assert_eq!(quote(r#"-DX="a b""#), r#""-DX=\"a b\"""#);
            assert_eq!(quote(r"C:\a b\"), r#""C:\a b\\""#);
            assert_eq!(quote(r"C:\a"), r"C:\a");
        } else {
            assert_eq!(quote("it's"), r"'it'\''s'");
            assert_eq!(quote("-DX=1"), "-DX=1");
        }
        assert_eq!(escape("a$b\nc"), "a$$b$^c");
        assert_eq!(path("C:/a b"), "C$:/a$ b");
        assert_eq!(rsp(&["a b".into(), "c\\d".into(), "e".into()]), r#""a b" "c\\d" e"#);
    }
}
