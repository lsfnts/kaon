//! Values of the build language, and the targets it defines.

use crate::rustc::Rustc;
use crate::toolchain::{Compiler, Machine};
use crate::util::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone)]
pub enum Value {
    Void,
    Str(Rc<str>),
    Int(i64),
    Bool(bool),
    Array(Rc<Vec<Value>>),
    Dict(Rc<Vec<(Rc<str>, Value)>>),
    File(Rc<File>),
    Feature(Rc<Feature>),
    Machine(Rc<Machine>),
    Compiler(Rc<Compiler>),
    Rustc(Rc<Rustc>),
    Target(Rc<Target>),
    BothLibs(Rc<BothLibs>),
    /// `extract_all_objects()`, and whether with the objects that the target got from others.
    Objects(Rc<Target>, bool),
    Custom(Rc<Custom>),
    /// One of the outputs of a custom target.
    CustomIndex(Rc<Custom>, usize),
    Generator(Rc<Generator>),
    GeneratedList(Rc<GeneratedList>),
    Include(Rc<IncludeDirs>),
    Dep(Rc<Dep>),
    Program(Rc<Program>),
    RunResult(Rc<Output>),
    Conf(Rc<RefCell<ConfData>>),
    Env(Rc<RefCell<EnvVars>>),
    Subproject(Rc<Subproject>),
    Module(&'static str),
    Meson,
    /// The same in a `kaon.build`, but for the version.
    Kaon,
    /// Stands for something that isn't available: what uses it is skipped.
    Disabler,
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(s.into())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Str(s.into())
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}
impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Self {
        Value::Array(Rc::new(v.into_iter().map(Into::into).collect()))
    }
}

pub struct Feature {
    pub name: String,
    /// `enabled`, `disabled` or `auto`.
    pub state: String,
}

/// A file in the source or build folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct File {
    pub built: bool,
    /// Relative to the source or build root, or absolute.
    pub path: String,
}

pub struct IncludeDirs {
    /// Relative to the source root.
    pub curdir: String,
    pub dirs: Vec<String>,
    pub system: bool,
}

pub struct Program {
    pub name: String,
    /// Empty if it wasn't found.
    pub cmd: Vec<String>,
}

pub struct Subproject {
    pub found: bool,
    pub vars: std::collections::HashMap<String, Value>,
}

#[derive(Default, Clone)]
pub struct ConfData {
    pub values: BTreeMap<String, (Value, String)>,
}

#[derive(Default, Clone)]
pub struct EnvVars {
    /// Name, how to combine (`set`, `prepend` or `append`), values, separator.
    pub ops: Vec<(String, &'static str, Vec<String>, String)>,
}

impl EnvVars {
    pub fn resolve(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for (name, how, values, sep) in &self.ops {
            let old = out.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).or(std::env::var(name).ok());
            let mut value = values.join(sep);
            match (*how, old.filter(|o| !o.is_empty())) {
                ("prepend", Some(o)) => value = format!("{value}{sep}{o}"),
                ("append", Some(o)) => value = format!("{o}{sep}{value}"),
                _ => {}
            }
            out.retain(|(n, _)| n != name);
            out.push((name.clone(), value));
        }
        out
    }
}

#[derive(Default)]
pub struct Dep {
    pub name: String,
    pub found: bool,
    pub version: String,
    /// From `declare_dependency()`: its parts are added to the targets that use it.
    pub internal: bool,
    pub include_dirs: Vec<Rc<IncludeDirs>>,
    pub compile_args: Vec<String>,
    pub link_args: Vec<String>,
    pub link_with: Vec<Rc<Target>>,
    pub link_whole: Vec<Rc<Target>>,
    pub sources: Vec<Value>,
    pub deps: Vec<Rc<Dep>>,
    pub variables: Vec<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Executable,
    Static,
    Shared,
    /// A shared library that is only loaded at run time.
    Module,
}

/// Something built by compiling and linking.
pub struct Target {
    pub name: String,
    pub kind: Kind,
    /// The folder it's defined in, relative to the source and build roots.
    pub subdir: String,
    pub filename: String,
    pub subproject: String,
    pub sources: Vec<File>,
    pub generated: Vec<(Rc<Custom>, Option<usize>)>,
    pub generated_lists: Vec<Rc<GeneratedList>>,
    /// Object files that aren't compiled here.
    pub objects: Vec<File>,
    /// Targets whose objects are used here, and whether also those that they got from others.
    pub extracted: Vec<(Rc<Target>, bool)>,
    pub include_dirs: Vec<Rc<IncludeDirs>>,
    pub embed_dirs: Vec<Rc<IncludeDirs>>,
    pub implicit_include: bool,
    /// Arguments for each language.
    pub args: BTreeMap<&'static str, Vec<String>>,
    pub pch: BTreeMap<&'static str, String>,
    pub link_args: Vec<String>,
    pub link_with: Vec<Rc<Target>>,
    pub link_whole: Vec<Rc<Target>>,
    pub link_depends: Vec<Value>,
    pub deps: Vec<Rc<Dep>>,
    pub overrides: Vec<(String, String)>,
    pub win_subsystem: String,
    pub build_by_default: bool,
    pub pic: Option<bool>,
    pub pie: Option<bool>,
    /// Runs on this machine, also in a cross build.
    pub native: bool,
    /// For targets with Rust sources.
    pub rust: Option<RustCrate>,
}

#[derive(Clone)]
pub struct RustCrate {
    /// `bin`, `rlib`, `staticlib`, `dylib`, `cdylib` or `proc-macro`.
    pub crate_type: String,
    /// Other names for the crates it uses: the library's, and the one in its source.
    pub names: Vec<(String, String)>,
}

impl Target {
    /// Whether only Rust can use this library.
    pub fn rust_abi(&self) -> bool {
        self.rust.as_ref().is_some_and(|r| matches!(r.crate_type.as_str(), "rlib" | "dylib" | "proc-macro"))
    }
    pub fn output(&self) -> String {
        join(&self.subdir, &self.filename)
    }
    pub fn private_dir(&self) -> String {
        self.output() + ".p"
    }
}

/// A step that runs a command.
pub struct Custom {
    pub name: String,
    pub subdir: String,
    pub inputs: Vec<Value>,
    pub outputs: Vec<String>,
    pub command: Vec<Value>,
    pub depfile: Option<String>,
    pub depend_files: Vec<File>,
    pub depends: Vec<Value>,
    pub depend_env: Vec<String>,
    pub always_stale: bool,
    pub build_by_default: bool,
    pub capture: bool,
    pub feed: bool,
    pub console: bool,
    pub env: Vec<(String, String)>,
    pub description: String,
    /// Only runs when asked for, and makes nothing: `run_target()`, and `alias_target()` without a command.
    pub run_only: bool,
}

impl Custom {
    pub fn output(&self, i: usize) -> String {
        join(&self.subdir, &self.outputs[i])
    }
}

pub struct BothLibs {
    pub shared: Rc<Target>,
    pub static_lib: Rc<Target>,
}

pub struct Generator {
    pub exe: Value,
    pub outputs: Vec<String>,
    pub arguments: Vec<String>,
    pub depfile: Option<String>,
    pub capture: bool,
    pub depends: Vec<Value>,
}

pub struct GeneratedList {
    pub generator: Rc<Generator>,
    pub subdir: String,
    pub inputs: Vec<Value>,
    pub extra_args: Vec<String>,
    pub preserve_path_from: Option<String>,
    pub env: Vec<(String, String)>,
}

pub struct TestSetup {
    pub name: String,
    pub env: Vec<(String, String)>,
    pub exe_wrapper: Vec<String>,
    pub timeout_multiplier: Option<f64>,
    pub exclude_suites: Vec<String>,
    pub is_default: bool,
}

pub struct Test {
    pub name: String,
    pub suites: Vec<String>,
    pub cmd: Vec<Value>,
    pub env: Vec<(String, String)>,
    pub workdir: String,
    pub timeout: i64,
    pub should_fail: bool,
    pub parallel: bool,
    pub priority: i64,
    pub depends: Vec<Value>,
    pub is_benchmark: bool,
}

pub enum AnyTarget {
    Build(Rc<Target>),
    Custom(Rc<Custom>),
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Void => "nothing",
            Value::Str(_) => "a string",
            Value::Int(_) => "a number",
            Value::Bool(_) => "a boolean",
            Value::Array(_) => "an array",
            Value::Dict(_) => "a dictionary",
            Value::File(_) => "a file",
            Value::Feature(_) => "a feature option",
            Value::Machine(_) => "a machine",
            Value::Compiler(_) | Value::Rustc(_) => "a compiler",
            Value::Target(t) => match t.kind {
                Kind::Executable => "an executable",
                _ => "a library",
            },
            Value::BothLibs(_) => "a library",
            Value::Objects(..) => "objects",
            Value::Custom(_) | Value::CustomIndex(..) => "a custom target",
            Value::Generator(_) => "a generator",
            Value::GeneratedList(_) => "generated files",
            Value::Include(_) => "include directories",
            Value::Dep(_) => "a dependency",
            Value::Program(_) => "a program",
            Value::RunResult(_) => "the result of a command",
            Value::Conf(_) => "configuration data",
            Value::Env(_) => "an environment",
            Value::Subproject(_) => "a subproject",
            Value::Module(_) => "a module",
            Value::Meson => "the meson object",
            Value::Kaon => "the kaon object",
            Value::Disabler => "a disabler",
        }
    }

    /// Text for `message()` and `format()`.
    pub fn display(&self, quote: bool) -> String {
        match self {
            Value::Str(s) if quote => format!("'{s}'"),
            Value::Str(s) => s.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Array(a) => format!("[{}]", a.iter().map(|v| v.display(true)).collect::<Vec<_>>().join(", ")),
            Value::Dict(d) => {
                let items: Vec<_> = d.iter().map(|(k, v)| format!("'{k}': {}", v.display(true))).collect();
                format!("{{{}}}", items.join(", "))
            }
            Value::File(f) => f.path.clone(),
            Value::Feature(f) => f.state.clone(),
            _ => format!("<{}>", self.type_name()),
        }
    }

    /// The items of nested arrays, one after the other.
    pub fn flatten(&self) -> Vec<Value> {
        fn add(v: &Value, out: &mut Vec<Value>) {
            match v {
                Value::Array(a) => a.iter().for_each(|v| add(v, out)),
                Value::Void => {}
                _ => out.push(v.clone()),
            }
        }
        let mut out = Vec::new();
        add(self, &mut out);
        out
    }

    pub fn has_disabler(&self) -> bool {
        match self {
            Value::Disabler => true,
            Value::Array(a) => a.iter().any(Value::has_disabler),
            Value::Dict(d) => d.iter().any(|(_, v)| v.has_disabler()),
            _ => false,
        }
    }

    pub fn equals(&self, o: &Value) -> bool {
        match (self, o) {
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.equals(y)),
            (Value::Dict(a), Value::Dict(b)) => {
                a.len() == b.len() && a.iter().all(|(k, v)| b.iter().any(|(l, w)| k == l && v.equals(w)))
            }
            (Value::File(a), Value::File(b)) => a == b,
            (Value::Feature(a), Value::Feature(b)) => a.name == b.name && a.state == b.state,
            (Value::Machine(a), Value::Machine(b)) => a == b,
            (Value::Compiler(a), Value::Compiler(b)) => Rc::ptr_eq(a, b) || (a.lang == b.lang && a.cmd == b.cmd),
            (Value::Rustc(a), Value::Rustc(b)) => Rc::ptr_eq(a, b) || a.cmd == b.cmd,
            (Value::Target(a), Value::Target(b)) => Rc::ptr_eq(a, b),
            (Value::BothLibs(a), Value::BothLibs(b)) => Rc::ptr_eq(a, b),
            (Value::Custom(a), Value::Custom(b)) => Rc::ptr_eq(a, b),
            (Value::CustomIndex(a, i), Value::CustomIndex(b, j)) => Rc::ptr_eq(a, b) && i == j,
            (Value::Generator(a), Value::Generator(b)) => Rc::ptr_eq(a, b),
            (Value::GeneratedList(a), Value::GeneratedList(b)) => Rc::ptr_eq(a, b),
            (Value::Dep(a), Value::Dep(b)) => Rc::ptr_eq(a, b),
            (Value::Include(a), Value::Include(b)) => Rc::ptr_eq(a, b),
            (Value::Program(a), Value::Program(b)) => a.cmd == b.cmd,
            (Value::Conf(a), Value::Conf(b)) => Rc::ptr_eq(a, b),
            (Value::Env(a), Value::Env(b)) => Rc::ptr_eq(a, b),
            (Value::Subproject(a), Value::Subproject(b)) => Rc::ptr_eq(a, b),
            (Value::Module(a), Value::Module(b)) => a == b,
            (Value::Meson, Value::Meson) | (Value::Kaon, Value::Kaon) => true,
            _ => false,
        }
    }
}
