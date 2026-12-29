//! Runs `kaon.build` and `meson.build` files: statements, expressions, and the methods of values.

use crate::options::{OptKind, OptValue, Options};
use crate::parse::{self, Args, BinOp, Expr, ExprKind, Stmt};
use crate::rustc::Rustc;
use crate::toolchain::*;
use crate::util::*;
use crate::value::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

/// The Meson release whose language this is.
pub const MESON_VERSION: &str = "1.13.1";

pub struct Error {
    pub msg: String,
    /// The innermost file and line.
    pub at: Option<(String, u32)>,
}

impl From<String> for Error {
    fn from(msg: String) -> Self {
        Error { msg, at: None }
    }
}
impl From<&str> for Error {
    fn from(msg: &str) -> Self {
        Error { msg: msg.to_string(), at: None }
    }
}

pub type R<T> = Result<T, Error>;

macro_rules! bail {
    ($($t:tt)*) => { return Err(Error::from(format!($($t)*))) };
}
pub(crate) use bail;

enum Flow {
    Next,
    Break,
    Continue,
    /// `subdir_done()`
    Done,
}

/// Keyword arguments. Each has to be taken: a leftover one is an error, not silently ignored.
pub struct Kw {
    pub what: String,
    map: Vec<(String, Value)>,
}

impl Kw {
    pub fn take(&mut self, name: &str) -> Option<Value> {
        let i = self.map.iter().position(|(k, _)| k == name)?;
        Some(self.map.remove(i).1)
    }
    pub fn set(&mut self, name: &str, v: Value) {
        self.map.push((name.into(), v));
    }
    pub fn list(&mut self, name: &str) -> Vec<Value> {
        self.take(name).map(|v| v.flatten()).unwrap_or_default()
    }
    pub fn strs(&mut self, name: &str) -> R<Vec<String>> {
        let what = format!("{}: `{name}`", self.what);
        self.list(name).iter().map(|v| str_of(v, &what)).collect()
    }
    pub fn str(&mut self, name: &str) -> R<Option<String>> {
        let what = format!("{}: `{name}`", self.what);
        self.take(name).map(|v| str_of(&v, &what)).transpose()
    }
    pub fn bool(&mut self, name: &str, default: bool) -> R<bool> {
        match self.take(name) {
            None => Ok(default),
            Some(Value::Bool(b)) => Ok(b),
            Some(v) => bail!("{}: `{name}` must be a boolean, not {}", self.what, v.type_name()),
        }
    }
    pub fn int(&mut self, name: &str, default: i64) -> R<i64> {
        match self.take(name) {
            None => Ok(default),
            Some(Value::Int(i)) => Ok(i),
            Some(v) => bail!("{}: `{name}` must be a number, not {}", self.what, v.type_name()),
        }
    }
    /// `required`: whether it is, and whether to look at all.
    pub fn required(&mut self, default: bool) -> R<(bool, bool)> {
        match self.take("required") {
            None => Ok((default, true)),
            Some(Value::Bool(b)) => Ok((b, true)),
            Some(Value::Feature(f)) => Ok((f.state == "enabled", f.state != "disabled")),
            Some(v) => bail!("{}: `required` must be a boolean or a feature, not {}", self.what, v.type_name()),
        }
    }
    /// Arguments that have no effect in Kaon.
    pub fn ignore(&mut self, names: &[&str]) {
        self.map.retain(|(k, _)| !names.contains(&k.as_str()));
    }
    pub fn end(self) -> R<()> {
        match self.map.first() {
            None => Ok(()),
            Some((k, _)) => bail!("{}: Kaon doesn't support the argument `{k}`", self.what),
        }
    }
}

pub fn str_of(v: &Value, what: &str) -> R<String> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        _ => bail!("{what} must be a string, not {}", v.type_name()),
    }
}

/// The exit code of a check with `run()` whose program didn't compile.
pub const NOT_COMPILED: i32 = i32::MIN;

pub struct PostScript {
    pub cmd: Vec<String>,
}

pub struct Interp {
    pub opts: Options,
    pub src: String,
    pub build: String,
    /// The source folder from the build folder, or absolute if they are on different drives.
    pub to_src: String,
    pub private: String,
    /// The folder being read, relative to the source root.
    pub subdir: String,
    /// The name of the subproject being read; empty for the main project.
    pub subproject: String,
    /// The folder of the (sub)project being read, relative to the source root.
    pub project_dir: String,
    pub vars: HashMap<String, Value>,
    pub compilers: BTreeMap<&'static str, Rc<Compiler>>,
    /// In a cross build, those for `native: true`, and what the native files say in `[binaries]`.
    pub native_compilers: BTreeMap<&'static str, Rc<Compiler>>,
    pub native_binaries: HashMap<String, Vec<String>>,
    pub rust: Option<Rc<Rustc>>,
    pub machine: Rc<Machine>,
    pub build_machine: Rc<Machine>,
    pub cross: bool,
    /// `[binaries]` and `[properties]` of the machine files.
    pub binaries: HashMap<String, Vec<String>>,
    pub properties: HashMap<String, Value>,
    pub cache: Rc<Cache>,
    pub project_name: String,
    pub project_version: String,
    pub project_license: Vec<String>,
    /// Arguments for all targets of a project, by subproject and language.
    /// and whether they are for `native: true`.
    pub project_args: HashMap<(String, &'static str, bool), Vec<String>>,
    pub project_link_args: HashMap<(String, &'static str, bool), Vec<String>>,
    pub project_deps: HashMap<(String, &'static str, bool), Vec<Rc<Dep>>>,
    pub global_args: HashMap<(&'static str, bool), Vec<String>>,
    pub global_link_args: HashMap<(&'static str, bool), Vec<String>>,
    pub targets: Vec<AnyTarget>,
    pub tests: Vec<Test>,
    pub test_setups: Vec<TestSetup>,
    pub post: Vec<PostScript>,
    /// Files that configure again when they change.
    pub regen: Vec<String>,
    pub summary: Vec<(String, Vec<(String, String)>)>,
    /// Where subprojects are, relative to the source root.
    pub subproject_dir: String,
    pub subprojects: HashMap<String, Option<Rc<Subproject>>>,
    pub dep_overrides: HashMap<String, Value>,
    pub dep_cache: HashMap<String, Rc<Dep>>,
    pub program_overrides: HashMap<String, Value>,
    pub program_cache: HashMap<String, Rc<Program>>,
    pub files_read: Vec<String>,
    pub verbose: bool,
    pub warned_install: bool,
}

pub fn feature(name: &str, state: &str) -> Value {
    Value::Feature(Rc::new(Feature { name: name.into(), state: state.into() }))
}

/// The number of arguments, checked. `max` may be `usize::MAX`.
pub fn arity(name: &str, args: &[Value], min: usize, max: usize) -> R<()> {
    if args.len() < min || args.len() > max {
        let want = if min == max {
            format!("{min}")
        } else if max == usize::MAX {
            format!("at least {min}")
        } else {
            format!("{min} to {max}")
        };
        bail!("{name}() takes {want} arguments, not {}", args.len());
    }
    Ok(())
}

impl Interp {
    /// The machine that a target is for.
    pub fn machine_of(&self, t: &Target) -> &Machine {
        if t.native && self.cross { &self.build_machine } else { &self.machine }
    }

    pub fn log(&self, s: impl AsRef<str>) {
        if !crate::is_agent_mode() {
            println!("{}", s.as_ref());
        }
    }

    pub fn warn(&self, s: impl AsRef<str>) {
        if crate::is_agent_mode() {
            eprintln!("[warn] {}", crate::strip_ansi(s.as_ref()));
        } else {
            println!("{} {}", crate::paint("WARNING:", 33), s.as_ref());
        }
    }

    /// Whether the file that runs is a `kaon.build`, whose language doesn't have to be that of Meson.
    pub fn in_kaon_file(&self) -> bool {
        self.files_read.last().is_some_and(|f| basename(f) == "kaon.build")
    }

    /// Runs the build file of the current folder.
    pub fn run_file(&mut self) -> R<()> {
        let Some(name) = build_file(&join(&self.src, &self.subdir)) else {
            bail!("the folder `{}` has no kaon.build or meson.build", self.subdir);
        };
        let rel = join(&self.subdir, name);
        let path = join(&self.src, &rel);
        let text = read(&path)?;
        self.regen.push(path);
        let block = parse::parse(&text).map_err(|e| Error { msg: e.msg, at: Some((rel.clone(), e.line)) })?;
        self.files_read.push(rel);
        self.block(&block)?;
        self.files_read.pop();
        Ok(())
    }

    fn locate<T>(&self, line: u32, r: R<T>) -> R<T> {
        r.map_err(|mut e| {
            if e.at.is_none() {
                e.at = Some((self.files_read.last().cloned().unwrap_or_default(), line));
            }
            e
        })
    }

    fn block(&mut self, stmts: &[Stmt]) -> R<Flow> {
        for s in stmts {
            match self.stmt(s)? {
                Flow::Next => {}
                f => return Ok(f),
            }
        }
        Ok(Flow::Next)
    }

    fn stmt(&mut self, s: &Stmt) -> R<Flow> {
        match s {
            Stmt::Expr(e) => {
                if let ExprKind::Call(name, _) = &e.kind
                    && name == "subdir_done"
                {
                    return Ok(Flow::Done);
                }
                self.eval(e)?;
            }
            Stmt::Assign(name, e) => {
                let v = self.eval(e)?;
                if let Value::Void = v {
                    return self.locate(e.line, Err("this has no value to assign".into()));
                }
                if ["meson", "host_machine", "build_machine", "target_machine"].contains(&name.as_str())
                    || name == "kaon" && self.in_kaon_file()
                {
                    return self.locate(e.line, Err(format!("`{name}` can't be assigned").into()));
                }
                // Configuration data is copied, as the variables are independent of each other.
                let v = match v {
                    Value::Conf(c) if matches!(e.kind, ExprKind::Id(_)) => {
                        Value::Conf(Rc::new(RefCell::new(c.borrow().clone())))
                    }
                    v => v,
                };
                self.vars.insert(name.clone(), v);
            }
            Stmt::PlusAssign(name, e) => {
                let r = self.eval(e)?;
                // Taken out of the variable, so that an array that nothing else holds grows in place.
                let l = self.vars.remove(name);
                let v = match l {
                    None => Err(format!("unknown variable `{name}`").into()),
                    Some(l) => add(l, r),
                };
                let v = self.locate(e.line, v)?;
                self.vars.insert(name.clone(), v);
            }
            Stmt::If(clauses, other) => {
                for (cond, body) in clauses {
                    match self.eval(cond)? {
                        Value::Bool(true) => return self.block(body),
                        Value::Bool(false) => {}
                        Value::Disabler => return Ok(Flow::Next),
                        v => {
                            let e = format!("a condition must be a boolean, not {}", v.type_name());
                            return self.locate(cond.line, Err(e.into()));
                        }
                    }
                }
                return self.block(other);
            }
            Stmt::Foreach(vars, items, body) => {
                let list = self.eval(items)?;
                let rows: Vec<Vec<Value>> = match (&list, vars.len()) {
                    (Value::Array(a), 1) => a.iter().map(|v| vec![v.clone()]).collect(),
                    (Value::Dict(d), 2) => d.iter().map(|(k, v)| vec![Value::Str(k.clone()), v.clone()]).collect(),
                    (Value::Disabler, _) => return Ok(Flow::Next),
                    _ => {
                        let e = format!("foreach with {} variables can't go through {}", vars.len(), list.type_name());
                        return self.locate(items.line, Err(e.into()));
                    }
                };
                drop(list);
                for row in rows {
                    for (name, v) in vars.iter().zip(row) {
                        self.vars.insert(name.clone(), v);
                    }
                    match self.block(body)? {
                        Flow::Next | Flow::Continue => {}
                        Flow::Break => break,
                        Flow::Done => return Ok(Flow::Done),
                    }
                }
            }
            Stmt::Break => return Ok(Flow::Break),
            Stmt::Continue => return Ok(Flow::Continue),
        }
        Ok(Flow::Next)
    }

    fn eval_args(&mut self, name: &str, args: &Args) -> R<(Vec<Value>, Kw)> {
        let pos = args.pos.iter().map(|a| self.eval(a)).collect::<R<Vec<_>>>()?;
        let mut map: Vec<(String, Value)> = Vec::new();
        for (k, e) in &args.kw {
            let v = self.eval(e)?;
            if k == "kwargs" {
                let Value::Dict(d) = v else {
                    return self.locate(e.line, Err(format!("{name}(): `kwargs` must be a dictionary").into()));
                };
                for (k, v) in d.iter() {
                    if map.iter().any(|(m, _)| **m == **k) {
                        return self.locate(e.line, Err(format!("{name}(): `{k}` is given twice").into()));
                    }
                    map.push((k.to_string(), v.clone()));
                }
            } else {
                if map.iter().any(|(m, _)| m == k) {
                    return self.locate(e.line, Err(format!("{name}(): `{k}` is given twice").into()));
                }
                map.push((k.clone(), v));
            }
        }
        Ok((pos, Kw { what: format!("{name}()"), map }))
    }

    pub fn eval(&mut self, e: &Expr) -> R<Value> {
        let r = self.eval_inner(e);
        self.locate(e.line, r)
    }

    fn eval_bool(&mut self, e: &Expr) -> R<Option<bool>> {
        match self.eval(e)? {
            Value::Bool(b) => Ok(Some(b)),
            Value::Disabler => Ok(None),
            v => bail!("expected a boolean, not {}", v.type_name()),
        }
    }

    fn eval_inner(&mut self, e: &Expr) -> R<Value> {
        Ok(match &e.kind {
            ExprKind::Str(s) => Value::Str(s.clone()),
            ExprKind::FStr(parts) => {
                let mut out = String::new();
                for (text, var) in parts {
                    out.push_str(text);
                    if let Some(name) = var {
                        out.push_str(&self.lookup(name)?.display(false));
                    }
                }
                out.into()
            }
            ExprKind::Num(n) => Value::Int(*n),
            ExprKind::Bool(b) => Value::Bool(*b),
            ExprKind::Id(name) => self.lookup(name)?,
            ExprKind::Array(items) => {
                let items = items.iter().map(|i| self.eval(i)).collect::<R<Vec<_>>>()?;
                Value::Array(Rc::new(items))
            }
            ExprKind::Dict(items) => {
                let mut out: Vec<(Rc<str>, Value)> = Vec::with_capacity(items.len());
                for (k, v) in items {
                    let Value::Str(k) = self.eval(k)? else { bail!("the keys of a dictionary must be strings") };
                    if out.iter().any(|(o, _)| *o == k) {
                        bail!("the dictionary has `{k}` twice");
                    }
                    let v = self.eval(v)?;
                    out.push((k, v));
                }
                Value::Dict(Rc::new(out))
            }
            ExprKind::Call(name, args) => {
                let (pos, kw) = self.eval_args(name, args)?;
                let keeps = ["is_disabler", "set_variable", "get_variable", "is_variable", "message", "summary"];
                if !keeps.contains(&name.as_str())
                    && (pos.iter().any(Value::has_disabler) || kw.map.iter().any(|(_, v)| v.has_disabler()))
                {
                    return Ok(Value::Disabler);
                }
                self.call(name, pos, kw)?
            }
            ExprKind::Method(obj, name, args) => {
                let obj = self.eval(obj)?;
                if let Value::Disabler = obj {
                    return Ok(if name == "found" { Value::Bool(false) } else { Value::Disabler });
                }
                let (pos, kw) = self.eval_args(name, args)?;
                if !matches!(obj, Value::Meson | Value::Kaon)
                    && (pos.iter().any(Value::has_disabler) || kw.map.iter().any(|(_, v)| v.has_disabler()))
                {
                    return Ok(Value::Disabler);
                }
                self.method(&obj, name, pos, kw)?
            }
            ExprKind::Index(obj, i) => {
                let (obj, i) = (self.eval(obj)?, self.eval(i)?);
                index(&obj, &i)?
            }
            ExprKind::Bin(op, l, r) => {
                let (l, r) = (self.eval(l)?, self.eval(r)?);
                binary(*op, l, r)?
            }
            ExprKind::And(l, r) => match self.eval_bool(l)? {
                Some(true) => self.eval_bool(r)?.map_or(Value::Disabler, Value::Bool),
                Some(false) => Value::Bool(false),
                None => Value::Disabler,
            },
            ExprKind::Or(l, r) => match self.eval_bool(l)? {
                Some(false) => self.eval_bool(r)?.map_or(Value::Disabler, Value::Bool),
                Some(true) => Value::Bool(true),
                None => Value::Disabler,
            },
            ExprKind::Not(v) => self.eval_bool(v)?.map_or(Value::Disabler, |b| Value::Bool(!b)),
            ExprKind::Neg(v) => match self.eval(v)? {
                Value::Int(i) => Value::Int(-i),
                v => bail!("`-` needs a number, not {}", v.type_name()),
            },
            ExprKind::Ternary(c, a, b) => match self.eval_bool(c)? {
                Some(true) => self.eval(a)?,
                Some(false) => self.eval(b)?,
                None => Value::Disabler,
            },
        })
    }

    pub fn lookup(&self, name: &str) -> R<Value> {
        if let Some(v) = self.vars.get(name) {
            return Ok(v.clone());
        }
        Ok(match name {
            "kaon" if self.in_kaon_file() => Value::Kaon,
            "meson" => Value::Meson,
            "host_machine" | "target_machine" => Value::Machine(self.machine.clone()),
            "build_machine" => Value::Machine(self.build_machine.clone()),
            _ => bail!("unknown variable `{name}`"),
        })
    }

    pub fn get_option(&self, name: &str) -> R<Value> {
        let own = if self.subproject.is_empty() { name.to_string() } else { format!("{}:{name}", self.subproject) };
        let main = self.opts.all.get(name);
        let Some(mut o) = self.opts.all.get(&own).or_else(|| main.filter(|o| !o.project)) else {
            bail!("unknown option `{name}`");
        };
        // An option of a subproject may take the value of the main project's.
        if let Some(m) = main.filter(|m| {
            o.yields && m.project && std::mem::discriminant(&m.kind) == std::mem::discriminant(&o.kind)
        }) {
            o = m;
        }
        Ok(match (&o.value, &o.kind) {
            (OptValue::Feature(s), OptKind::Feature) if s == "auto" && name != "auto_features" => {
                feature(name, &self.opts.text("auto_features"))
            }
            (OptValue::Feature(s), _) => feature(name, s),
            (OptValue::Str(s), _) => s.as_str().into(),
            (OptValue::Bool(b), _) => Value::Bool(*b),
            (OptValue::Int(i), _) => Value::Int(*i),
            (OptValue::Array(a), _) => a.clone().into(),
        })
    }

    fn method(&mut self, obj: &Value, name: &str, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let what = kw.what.clone();
        let str_arg = |i: usize| -> R<String> {
            match args.get(i) {
                Some(v) => str_of(v, &format!("{what}: argument {}", i + 1)),
                None => bail!("{what} takes more arguments"),
            }
        };
        let v = match obj {
            Value::Str(s) => return string_method(s, name, &args),
            Value::Kaon if name == "version" => return Ok(env!("CARGO_PKG_VERSION").into()),
            Value::Meson | Value::Kaon => return self.meson_method(name, args, kw),
            Value::Compiler(c) => return self.compiler_method(&c.clone(), name, args, kw),
            Value::Rustc(r) => return self.rustc_method(&r.clone(), name, args, kw),
            Value::Module(m) => return self.module_method(m, name, args, kw),
            Value::Int(i) => match name {
                "is_even" => Value::Bool(i % 2 == 0),
                "is_odd" => Value::Bool(i % 2 != 0),
                "to_string" => {
                    let fill = kw.int("fill", 0)?.clamp(0, 1000) as usize;
                    format!("{i:0fill$}").into()
                }
                _ => bail!("a number has no method `{name}`"),
            },
            Value::Bool(b) => match name {
                "to_int" => Value::Int(i64::from(*b)),
                "to_string" => match args.len() {
                    2 => args[usize::from(!*b)].clone(),
                    _ => b.to_string().into(),
                },
                _ => bail!("a boolean has no method `{name}`"),
            },
            Value::Array(a) => match name {
                "length" => Value::Int(a.len() as i64),
                "contains" => {
                    arity(name, &args, 1, 1)?;
                    fn has(a: &[Value], v: &Value) -> bool {
                        a.iter().any(|x| x.equals(v) || matches!(x, Value::Array(i) if has(i, v)))
                    }
                    Value::Bool(has(a, &args[0]))
                }
                "get" => {
                    arity(name, &args, 1, 2)?;
                    match (index(obj, &args[0]), args.get(1)) {
                        (Err(_), Some(d)) => d.clone(),
                        (r, _) => r?,
                    }
                }
                "flatten" => Value::Array(Rc::new(obj.flatten())),
                "slice" => {
                    let get = |i: usize| match args.get(i) {
                        Some(Value::Int(n)) => Some(*n),
                        _ => None,
                    };
                    let len = a.len() as i64;
                    let step = kw.int("step", 1)?;
                    if step == 0 {
                        bail!("slice(): `step` can't be 0");
                    }
                    // As in Python: backwards goes from the last item to before the first one.
                    let (low, high) = if step > 0 { (0, len) } else { (-1, len - 1) };
                    let at = |n: i64| (if n < 0 { n + len } else { n }).clamp(low, high);
                    let (mut i, to) = match step > 0 {
                        true => (get(0).map_or(low, at), get(1).map_or(high, at)),
                        false => (get(0).map_or(high, at), get(1).map_or(low, at)),
                    };
                    let mut items = Vec::new();
                    while if step > 0 { i < to } else { i > to } {
                        items.push(a[i as usize].clone());
                        i += step;
                    }
                    Value::Array(Rc::new(items))
                }
                _ => bail!("an array has no method `{name}`"),
            },
            Value::Dict(d) => match name {
                "keys" => {
                    let mut k: Vec<_> = d.iter().map(|(k, _)| k.clone()).collect();
                    k.sort();
                    Value::Array(Rc::new(k.into_iter().map(Value::Str).collect()))
                }
                "values" => {
                    let mut items: Vec<_> = d.iter().collect();
                    items.sort_by(|a, b| a.0.cmp(&b.0));
                    Value::Array(Rc::new(items.into_iter().map(|(_, v)| v.clone()).collect()))
                }
                "has_key" => {
                    let k = str_arg(0)?;
                    Value::Bool(d.iter().any(|(x, _)| **x == *k))
                }
                "get" => {
                    let k = str_arg(0)?;
                    match (d.iter().find(|(x, _)| **x == *k), args.get(1)) {
                        (Some((_, v)), _) => v.clone(),
                        (None, Some(d)) => d.clone(),
                        _ => bail!("the dictionary has no `{k}`"),
                    }
                }
                _ => bail!("a dictionary has no method `{name}`"),
            },
            Value::Feature(f) => {
                let cond = match args.first() {
                    Some(Value::Bool(b)) => *b,
                    _ => false,
                };
                match name {
                    "enabled" => Value::Bool(f.state == "enabled"),
                    "disabled" => Value::Bool(f.state == "disabled"),
                    "auto" => Value::Bool(f.state == "auto"),
                    "allowed" => Value::Bool(f.state != "disabled"),
                    "disable_auto_if" => {
                        feature(&f.name, if cond && f.state == "auto" { "disabled" } else { &f.state })
                    }
                    "enable_auto_if" => feature(&f.name, if cond && f.state == "auto" { "enabled" } else { &f.state }),
                    "enable_if" | "disable_if" | "require" => {
                        let message = kw.str("error_message")?.map(|m| format!(": {m}")).unwrap_or_default();
                        let (hit, to, clash) = match name {
                            "enable_if" => (cond, "enabled", "disabled"),
                            "disable_if" => (cond, "disabled", "enabled"),
                            _ => (!cond, "disabled", "enabled"),
                        };
                        if hit && f.state == clash {
                            bail!("option `{}` can't be {clash}{message}", f.name);
                        }
                        feature(&f.name, if hit { to } else { &f.state })
                    }
                    _ => bail!("a feature option has no method `{name}`"),
                }
            }
            Value::Machine(m) => match name {
                "system" | "subsystem" => m.system.as_str().into(),
                "kernel" => match m.system.as_str() {
                    "windows" => "nt",
                    "darwin" | "ios" | "tvos" | "visionos" => "xnu",
                    "android" => "linux",
                    s => s,
                }
                .into(),
                "cpu_family" => m.cpu_family.as_str().into(),
                "cpu" => m.cpu.as_str().into(),
                "endian" => m.endian.as_str().into(),
                _ => bail!("a machine has no method `{name}`"),
            },
            Value::RunResult(o) => match name {
                "returncode" => Value::Int(i64::from(o.code)),
                "stdout" => o.out.as_str().into(),
                "stderr" => o.err.as_str().into(),
                "compiled" => Value::Bool(o.code != NOT_COMPILED),
                _ => bail!("the result of a command has no method `{name}`"),
            },
            Value::Program(p) => match name {
                "found" => Value::Bool(!p.cmd.is_empty()),
                "full_path" | "path" => p.cmd.last().cloned().unwrap_or_default().into(),
                "cmd_array" => p.cmd.clone().into(),
                "version" => self.program_version(p, "--version")?.into(),
                // Python installations have a few more.
                "language_version" => {
                    let code = "import sys; print('%d.%d' % sys.version_info[:2])";
                    let cmd: Vec<String> = p.cmd.iter().cloned().chain(["-c".into(), code.into()]).collect();
                    run(&cmd, "", &[], None)?.out.trim().into()
                }
                _ => bail!("a program has no method `{name}`"),
            },
            Value::Target(t) => match name {
                "full_path" | "path" => join(&self.build, &t.output()).into(),
                "name" => t.name.as_str().into(),
                "found" => Value::Bool(true),
                "extract_all_objects" => Value::Objects(t.clone(), kw.bool("recursive", true)?),
                "private_dir_include" => Value::Include(Rc::new(IncludeDirs {
                    curdir: String::new(),
                    dirs: vec![join(&self.build, &t.private_dir())],
                    system: false,
                })),
                _ => bail!("Kaon doesn't support the method `{name}` of a target"),
            },
            Value::BothLibs(b) => match name {
                "get_shared_lib" => Value::Target(b.shared.clone()),
                "get_static_lib" => Value::Target(b.static_lib.clone()),
                "full_path" | "path" => join(&self.build, &b.shared.output()).into(),
                "name" => b.shared.name.as_str().into(),
                "found" => Value::Bool(true),
                "extract_all_objects" => Value::Objects(b.shared.clone(), kw.bool("recursive", true)?),
                "private_dir_include" => Value::Include(Rc::new(IncludeDirs {
                    curdir: String::new(),
                    dirs: vec![join(&self.build, &b.shared.private_dir())],
                    system: false,
                })),
                _ => bail!("Kaon doesn't support the method `{name}` of a library"),
            },
            Value::Generator(g) => match name {
                "process" => {
                    let extra_args = kw.strs("extra_args")?;
                    let preserve_path_from = kw.str("preserve_path_from")?;
                    let env = kw.take("env").map(|e| self.env_of(&e)).transpose()?.map(|e| e.resolve()).unwrap_or_default();
                    let mut inputs = Vec::new();
                    for v in args.iter().flat_map(Value::flatten) {
                        inputs.push(match v {
                            Value::Str(_) => Value::File(Rc::new(self.source_file(&v)?)),
                            v => v,
                        });
                    }
                    Value::GeneratedList(Rc::new(GeneratedList {
                        generator: g.clone(),
                        subdir: self.subdir.clone(),
                        inputs,
                        extra_args,
                        preserve_path_from,
                        env,
                    }))
                }
                _ => bail!("a generator has no method `{name}`"),
            },
            Value::Custom(c) => match name {
                "full_path" => join(&self.build, &c.output(0)).into(),
                "to_list" => {
                    Value::Array(Rc::new((0..c.outputs.len()).map(|i| Value::CustomIndex(c.clone(), i)).collect()))
                }
                _ => bail!("a custom target has no method `{name}`"),
            },
            Value::CustomIndex(c, i) if name == "full_path" => join(&self.build, &c.output(*i)).into(),
            Value::File(f) if name == "full_path" => self.full_path(f).into(),
            Value::Dep(d) => match name {
                "found" => Value::Bool(d.found),
                "name" => d.name.as_str().into(),
                "version" => if d.version.is_empty() { "unknown" } else { d.version.as_str() }.into(),
                "type_name" => match (d.found, d.internal) {
                    (false, _) => "not-found",
                    (_, true) => "internal",
                    _ => "library",
                }
                .into(),
                "get_variable" => {
                    let own = kw.str(if d.internal { "internal" } else { "pkgconfig" })?;
                    let key = own.or(args.first().map(|v| str_of(v, &what)).transpose()?).unwrap_or_default();
                    kw.ignore(&["pkgconfig", "internal", "cmake", "configtool", "system"]);
                    match (d.variables.iter().find(|(k, _)| *k == key), kw.str("default_value")?) {
                        (Some((_, v)), _) => v.as_str().into(),
                        (None, Some(v)) => v.into(),
                        _ => bail!("the dependency `{}` has no variable `{key}`", d.name),
                    }
                }
                "partial_dependency" => {
                    let (c, l) = (kw.bool("compile_args", false)?, kw.bool("link_args", false)?);
                    let (w, i) = (kw.bool("link_whole", false)?, kw.bool("includes", false)?);
                    let (lib, s) = (kw.bool("links", false)?, kw.bool("sources", false)?);
                    fn part(d: &Dep, keep: &[bool; 6]) -> Dep {
                        let [c, l, lib, w, i, s] = *keep;
                        // The arguments of libraries outside of the build count as one thing: the include folders and
                        // libraries among them can't be told apart from the rest.
                        let (c, l) = if d.internal { (c, l) } else { (c || i, l || lib) };
                        Dep {
                            name: d.name.clone(),
                            found: d.found,
                            version: d.version.clone(),
                            internal: d.internal,
                            include_dirs: if i { d.include_dirs.clone() } else { vec![] },
                            compile_args: if c { d.compile_args.clone() } else { vec![] },
                            link_args: if l { d.link_args.clone() } else { vec![] },
                            link_with: if lib { d.link_with.clone() } else { vec![] },
                            link_whole: if w { d.link_whole.clone() } else { vec![] },
                            sources: if s { d.sources.clone() } else { vec![] },
                            deps: d.deps.iter().map(|d| Rc::new(part(d, keep))).collect(),
                            variables: d.variables.clone(),
                        }
                    }
                    Value::Dep(Rc::new(part(d, &[c, l, lib, w, i, s])))
                }
                _ => bail!("Kaon doesn't support the method `{name}` of a dependency"),
            },
            Value::Subproject(s) => match name {
                "found" => Value::Bool(s.found),
                "get_variable" => {
                    let k = str_arg(0)?;
                    match (s.vars.get(&k), args.get(1)) {
                        (Some(v), _) => v.clone(),
                        (None, Some(d)) => d.clone(),
                        _ => bail!("the subproject has no variable `{k}`"),
                    }
                }
                _ => bail!("a subproject has no method `{name}`"),
            },
            Value::Conf(c) => {
                let mut c = c.borrow_mut();
                match name {
                    "set" | "set_quoted" | "set10" => {
                        arity(name, &args, 2, 2)?;
                        let k = str_arg(0)?;
                        let v = match (name, &args[1]) {
                            ("set_quoted", Value::Str(s)) => {
                                format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")).into()
                            }
                            ("set10", Value::Bool(b)) => Value::Int(i64::from(*b)),
                            ("set", v @ (Value::Str(_) | Value::Int(_) | Value::Bool(_))) => v.clone(),
                            (_, v) => bail!("{name}() can't store {}", v.type_name()),
                        };
                        c.values.insert(k, (v, kw.str("description")?.unwrap_or_default()));
                        Value::Void
                    }
                    "has" => Value::Bool(c.values.contains_key(&str_arg(0)?)),
                    "get" | "get_unquoted" => {
                        let k = str_arg(0)?;
                        match (c.values.get(&k), args.get(1)) {
                            (Some((Value::Str(s), _)), _) if name == "get_unquoted" => {
                                s.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(s).into()
                            }
                            (Some((v, _)), _) => v.clone(),
                            (None, Some(d)) => d.clone(),
                            _ => bail!("the configuration data has no `{k}`"),
                        }
                    }
                    "keys" => c.values.keys().map(|k| k.as_str().into()).collect::<Vec<Value>>().into(),
                    "merge_from" => {
                        let Some(Value::Conf(o)) = args.first() else { bail!("merge_from() needs configuration data") };
                        let other = o.borrow().values.clone();
                        c.values.extend(other);
                        Value::Void
                    }
                    _ => bail!("configuration data has no method `{name}`"),
                }
            }
            Value::Env(e) => {
                let how = match name {
                    "set" => "set",
                    "prepend" => "prepend",
                    "append" => "append",
                    _ => bail!("an environment has no method `{name}`"),
                };
                let mut values = args.iter().map(|v| str_of(v, &what)).collect::<R<Vec<_>>>()?;
                if values.len() < 2 {
                    bail!("{name}() needs a name and a value");
                }
                let var = values.remove(0);
                let sep = kw.str("separator")?.unwrap_or_else(|| if WINDOWS { ";" } else { ":" }.into());
                e.borrow_mut().ops.push((var, how, values, sep));
                Value::Void
            }
            _ => bail!("{} has no method `{name}`", obj.type_name()),
        };
        kw.end()?;
        Ok(v)
    }

    pub fn full_path(&self, f: &File) -> String {
        normalize(&join(if f.built { &self.build } else { &self.src }, &f.path))
    }

    /// A file's path from the build folder, which commands run in.
    pub fn from_build(&self, f: &File) -> String {
        if f.built { f.path.clone() } else { join(&self.to_src, &f.path) }
    }

    fn meson_method(&mut self, name: &str, args: Vec<Value>, mut kw: Kw) -> R<Value> {
        let what = kw.what.clone();
        let str_arg = |i: usize| -> R<String> {
            match args.get(i) {
                Some(v) => str_of(v, &format!("{what}: argument {}", i + 1)),
                None => bail!("{what} takes more arguments"),
            }
        };
        let v: Value = match name {
            "version" => MESON_VERSION.into(),
            "project_name" => self.project_name.as_str().into(),
            "project_version" => self.project_version.as_str().into(),
            "project_license" => self.project_license.clone().into(),
            "source_root" | "global_source_root" => self.src.as_str().into(),
            "build_root" | "global_build_root" => self.build.as_str().into(),
            "project_source_root" => join(&self.src, &self.project_dir).into(),
            "project_build_root" => join(&self.build, &self.project_dir).into(),
            "current_source_dir" => join(&self.src, &self.subdir).into(),
            "current_build_dir" => join(&self.build, &self.subdir).into(),
            "backend" => "ninja".into(),
            "is_subproject" => Value::Bool(!self.subproject.is_empty()),
            "is_cross_build" => Value::Bool(self.cross),
            "is_unity" => Value::Bool(match self.opts.text("unity").as_str() {
                "on" | "smart" => true,
                "subprojects" => !self.subproject.is_empty(),
                _ => false,
            }),
            "can_run_host_binaries" | "has_exe_wrapper" => Value::Bool(
                !self.cross
                    || (self.machine.system == self.build_machine.system
                        && self.machine.cpu_family == self.build_machine.cpu_family)
                    || self.binaries.contains_key("exe_wrapper"),
            ),
            "build_options" => "".into(),
            "get_compiler" => {
                let native = kw.bool("native", false)?;
                let l = str_arg(0)?;
                if native && self.cross && l != "rust" {
                    if !self.native_compilers.contains_key(l.as_str()) {
                        self.find_native_compilers()?;
                    }
                    match self.native_compilers.get(l.as_str()) {
                        Some(c) => Value::Compiler(c.clone()),
                        None => bail!("the project doesn't use the language `{l}`"),
                    }
                } else {
                    match (self.compilers.get(l.as_str()), &self.rust) {
                        (Some(c), _) => Value::Compiler(c.clone()),
                        (_, Some(r)) if l == "rust" => Value::Rustc(r.clone()),
                        _ => bail!("the project doesn't use the language `{l}`"),
                    }
                }
            }
            "get_external_property" | "has_external_property" | "get_cross_property" => {
                kw.ignore(&["native"]);
                let k = str_arg(0)?;
                match (self.properties.get(&k), args.get(1)) {
                    (v, _) if name == "has_external_property" => Value::Bool(v.is_some()),
                    (Some(v), _) => v.clone(),
                    (None, Some(d)) => d.clone(),
                    _ => bail!("the machine file has no property `{k}`"),
                }
            }
            "add_postconf_script" => {
                let cmd = self.command_line(&args)?;
                self.post.push(PostScript { cmd });
                Value::Void
            }
            "add_devenv" | "add_dist_script" => Value::Void,
            "add_install_script" => {
                self.warn_install();
                return Ok(Value::Void);
            }
            "override_dependency" => {
                arity(name, &args, 2, 2)?;
                kw.ignore(&["static", "native"]);
                self.dep_overrides.insert(str_arg(0)?, args[1].clone());
                Value::Void
            }
            "override_find_program" => {
                arity(name, &args, 2, 2)?;
                self.program_overrides.insert(str_arg(0)?, args[1].clone());
                Value::Void
            }
            _ => bail!("Kaon doesn't support meson.{name}()"),
        };
        kw.end()?;
        Ok(v)
    }

    /// A command to run while configuring, with absolute paths.
    pub fn command_line(&mut self, args: &[Value]) -> R<Vec<String>> {
        let mut out = Vec::new();
        for a in args.iter().flat_map(Value::flatten) {
            match &a {
                Value::Str(s) => out.push(s.to_string()),
                Value::File(f) => {
                    let p = self.full_path(f);
                    self.regen.push(p.clone());
                    out.push(p);
                }
                Value::Program(p) if p.cmd.is_empty() => bail!("the program `{}` wasn't found", p.name),
                Value::Program(p) => out.extend(p.cmd.iter().cloned()),
                Value::Compiler(c) => out.extend(c.cmd.iter().cloned()),
                Value::Rustc(r) => out.extend(r.cmd.iter().cloned()),
                v => bail!("a command that runs now can't have {}", v.type_name()),
            }
        }
        // The first one may be a program by name, or a script.
        if let Some(first) = args.first().map(Value::flatten).and_then(|f| f.first().cloned())
            && let Some(p) = self.program_of(&first)?
        {
            out.splice(..1, p.cmd.iter().cloned());
        }
        if out.is_empty() {
            bail!("the command is empty");
        }
        Ok(out)
    }

    /// How to run a string or file that is the first part of a command. `None` for other values.
    pub fn program_of(&mut self, v: &Value) -> R<Option<Rc<Program>>> {
        let name = match v {
            Value::Str(s) => s.to_string(),
            Value::File(f) => self.full_path(f),
            _ => return Ok(None),
        };
        let p = self.find_program(&name, &[])?;
        if p.cmd.is_empty() {
            bail!("the program `{name}` wasn't found");
        }
        Ok(Some(p))
    }

    pub fn program_version(&mut self, p: &Program, arg: &str) -> R<String> {
        let cmd: Vec<String> = p.cmd.iter().cloned().chain([arg.to_string()]).collect();
        let o = run(&cmd, "", &[], None)?;
        let text = if o.out.trim().is_empty() { o.err } else { o.out };
        let version = text
            .split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
            .map(|w| w.trim_start_matches('v'))
            .find(|w| w.contains('.') && w.starts_with(|c: char| c.is_ascii_digit()));
        Ok(version.unwrap_or("unknown").to_string())
    }

    /// Looks for a program: overrides, the machine file, the current source folder, `PATH`.
    pub fn find_program(&mut self, name: &str, dirs: &[String]) -> R<Rc<Program>> {
        if let Some(ov) = self.program_overrides.get(name) {
            match ov {
                Value::Program(p) => return Ok(p.clone()),
                Value::File(f) => return Ok(Rc::new(Program { name: name.into(), cmd: vec![self.full_path(f)] })),
                Value::Target(t) => {
                    return Ok(Rc::new(Program { name: name.into(), cmd: vec![join(&self.build, &t.output())] }));
                }
                _ => {}
            }
        }
        if let Some(cmd) = self.binaries.get(name) {
            return Ok(Rc::new(Program { name: name.into(), cmd: cmd.clone() }));
        }
        let key = format!("{}|{name}|{dirs:?}", self.subdir);
        if let Some(p) = self.program_cache.get(&key) {
            return Ok(p.clone());
        }
        let here = join(&self.src, &self.subdir);
        let in_dirs = dirs.iter().chain([&here]).map(|d| join(d, name)).find(|p| is_file(p));
        let cmd = match in_dirs {
            Some(p) => {
                let p = normalize(&p);
                let mut cmd = Vec::new();
                // Windows doesn't look at the `#!` line of a script, and others only if it may be executed.
                if which(&p).is_none()
                    && let Ok(text) = read(&p)
                    && let Some(line) = text.lines().next().and_then(|l| l.strip_prefix("#!"))
                {
                    let mut words: Vec<&str> = line.split_whitespace().collect();
                    if words.first().is_some_and(|w| basename(w) == "env") {
                        words.remove(0);
                    }
                    if let Some(exe) = words.first().and_then(|w| which(basename(w))) {
                        cmd.push(exe);
                        cmd.extend(words[1..].iter().map(|w| w.to_string()));
                    }
                }
                cmd.push(p);
                cmd
            }
            None => which(name).into_iter().collect(),
        };
        let p = Rc::new(Program { name: name.into(), cmd });
        self.program_cache.insert(key, p.clone());
        Ok(p)
    }
}

pub fn index(obj: &Value, i: &Value) -> R<Value> {
    let at = |n: i64, len: usize| -> R<usize> {
        let j = if n < 0 { n + len as i64 } else { n };
        if j < 0 || j >= len as i64 {
            bail!("the index {n} is out of range, as there are {len} items");
        }
        Ok(j as usize)
    };
    Ok(match (obj, i) {
        (Value::Array(a), Value::Int(n)) => a[at(*n, a.len())?].clone(),
        (Value::Str(s), Value::Int(n)) => {
            let c: Vec<char> = s.chars().collect();
            c[at(*n, c.len())?].to_string().into()
        }
        (Value::Custom(c), Value::Int(n)) => Value::CustomIndex(c.clone(), at(*n, c.outputs.len())?),
        (Value::Dict(d), Value::Str(k)) => match d.iter().find(|(x, _)| x == k) {
            Some((_, v)) => v.clone(),
            None => bail!("the dictionary has no `{k}`"),
        },
        (Value::Disabler, _) | (_, Value::Disabler) => Value::Disabler,
        _ => bail!("{} can't be indexed with {}", obj.type_name(), i.type_name()),
    })
}

fn add(l: Value, r: Value) -> R<Value> {
    Ok(match (l, r) {
        (Value::Array(mut a), r) => {
            let items = Rc::make_mut(&mut a);
            match r {
                Value::Array(b) => items.extend(b.iter().cloned()),
                r => items.push(r),
            }
            Value::Array(a)
        }
        (Value::Disabler, _) | (_, Value::Disabler) => Value::Disabler,
        (Value::Str(a), Value::Str(b)) => format!("{a}{b}").into(),
        (Value::Int(a), Value::Int(b)) => Value::Int(a + b),
        (Value::Dict(mut a), Value::Dict(b)) => {
            let items = Rc::make_mut(&mut a);
            for (k, v) in b.iter() {
                match items.iter_mut().find(|(x, _)| x == k) {
                    Some(i) => i.1 = v.clone(),
                    None => items.push((k.clone(), v.clone())),
                }
            }
            Value::Dict(a)
        }
        (l, r) => bail!("can't add {} to {}", r.type_name(), l.type_name()),
    })
}

fn binary(op: BinOp, l: Value, r: Value) -> R<Value> {
    use BinOp::*;
    if op == Add {
        return add(l, r);
    }
    if matches!(l, Value::Disabler) || matches!(r, Value::Disabler) {
        return Ok(Value::Disabler);
    }
    Ok(match (op, &l, &r) {
        (Div, Value::Str(a), Value::Str(b)) => join_text(a, b).into(),
        (Sub | Mul | Div | Mod, Value::Int(a), Value::Int(b)) => {
            if *b == 0 && matches!(op, Div | Mod) {
                bail!("division by zero");
            }
            if *a == i64::MIN && *b == -1 && matches!(op, Div | Mod) {
                bail!("integer overflow");
            }
            Value::Int(match op {
                Sub => a - b,
                Mul => a * b,
                Div => a.div_euclid(*b),
                _ => a.rem_euclid(*b),
            })
        }
        (Eq | Ne, _, _) => {
            if std::mem::discriminant(&l) != std::mem::discriminant(&r) {
                bail!("can't compare {} with {}", l.type_name(), r.type_name());
            }
            Value::Bool(l.equals(&r) == (op == Eq))
        }
        (Lt | Le | Gt | Ge, _, _) => {
            let ord = match (&l, &r) {
                (Value::Int(a), Value::Int(b)) => a.cmp(b),
                (Value::Str(a), Value::Str(b)) => a.cmp(b),
                _ => bail!("can't order {} and {}", l.type_name(), r.type_name()),
            };
            Value::Bool(match op {
                Lt => ord.is_lt(),
                Le => ord.is_le(),
                Gt => ord.is_gt(),
                _ => ord.is_ge(),
            })
        }
        (In | NotIn, _, _) => {
            let has = match (&l, &r) {
                (_, Value::Array(a)) => a.iter().any(|x| x.equals(&l)),
                (Value::Str(k), Value::Dict(d)) => d.iter().any(|(x, _)| x == k),
                (Value::Str(a), Value::Str(b)) => b.contains(&**a),
                _ => bail!("can't look for {} in {}", l.type_name(), r.type_name()),
            };
            Value::Bool(has == (op == In))
        }
        _ => bail!("this operator doesn't work with {} and {}", l.type_name(), r.type_name()),
    })
}

/// `a / b` in the language: an empty `b` ends the path with a slash.
pub fn join_text(a: &str, b: &str) -> String {
    let (a, b) = (slashes(a), slashes(b));
    if b.is_empty() && !a.is_empty() && !a.ends_with('/') { a + "/" } else { join(&a, &b) }
}

fn string_method(s: &str, name: &str, args: &[Value]) -> R<Value> {
    let arg = |i: usize| -> R<String> {
        match args.get(i) {
            Some(v) => str_of(v, &format!("{name}(): argument {}", i + 1)),
            None => bail!("{name}() takes more arguments"),
        }
    };
    Ok(match name {
        "format" => {
            let list = args.iter().map(|a| a.display(false)).collect::<Vec<_>>();
            let mut out = String::with_capacity(s.len());
            let mut rest = s;
            while let Some(at) = rest.find('@') {
                out.push_str(&rest[..at]);
                let after = &rest[at + 1..];
                let digits = after.bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0 && after[digits..].starts_with('@') {
                    let i: usize = after[..digits].parse().unwrap_or(usize::MAX);
                    match list.get(i) {
                        Some(v) => out.push_str(v),
                        None => bail!("format() has no argument {i}"),
                    }
                    rest = &after[digits + 1..];
                } else {
                    out.push('@');
                    rest = after;
                }
            }
            out.push_str(rest);
            out.into()
        }
        "strip" => match args.first() {
            None => s.trim().into(),
            Some(_) => {
                let set = arg(0)?;
                s.trim_matches(|c| set.contains(c)).into()
            }
        },
        "to_upper" => s.to_uppercase().into(),
        "to_lower" => s.to_lowercase().into(),
        "to_int" => {
            let t = s.trim().to_ascii_lowercase();
            let n = match t.get(..2) {
                Some("0x") => i64::from_str_radix(&t[2..], 16).ok(),
                Some("0o") => i64::from_str_radix(&t[2..], 8).ok(),
                Some("0b") => i64::from_str_radix(&t[2..], 2).ok(),
                _ => t.parse().ok(),
            };
            match n {
                Some(n) => Value::Int(n),
                None => bail!("`{s}` is not a number"),
            }
        }
        "to_string" => s.into(),
        "contains" => Value::Bool(s.contains(&arg(0)?)),
        "startswith" => Value::Bool(s.starts_with(&arg(0)?)),
        "endswith" => Value::Bool(s.ends_with(&arg(0)?)),
        "split" => match args.first() {
            None => s.split_whitespace().map(Value::from).collect::<Vec<_>>().into(),
            Some(_) => s.split(&arg(0)?).map(Value::from).collect::<Vec<_>>().into(),
        },
        "splitlines" => {
            let text = s.replace("\r\n", "\n").replace('\r', "\n");
            text.lines().map(Value::from).collect::<Vec<_>>().into()
        }
        "join" => {
            let items: Vec<Value> = args.iter().flat_map(Value::flatten).collect();
            let items = items.iter().map(|v| str_of(v, "join(): each item")).collect::<R<Vec<_>>>()?;
            items.join(s).into()
        }
        "replace" => s.replace(&arg(0)?, &arg(1)?).into(),
        "underscorify" => {
            s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect::<String>().into()
        }
        "substring" => {
            let len = s.chars().count() as i64;
            let get = |i: usize, d: i64| match args.get(i) {
                Some(Value::Int(n)) => (if *n < 0 { n + len } else { *n }).clamp(0, len),
                _ => d,
            };
            let (from, to) = (get(0, 0), get(1, len));
            s.chars().skip(from as usize).take((to - from).max(0) as usize).collect::<String>().into()
        }
        "version_compare" => {
            let conds = args.iter().map(|v| str_of(v, "version_compare()")).collect::<R<Vec<_>>>()?;
            Value::Bool(conds.iter().all(|c| version_ok(s, c)))
        }
        "length" => Value::Int(s.chars().count() as i64),
        _ => bail!("a string has no method `{name}`"),
    })
}
