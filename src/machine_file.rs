//! Native and cross files: compilers, programs, options and the machine to build for.

use crate::interp::Interp;
use crate::parse::{self, BinOp, Expr, ExprKind};
use crate::toolchain::Machine;
use crate::util::*;
use crate::value::Value;
use std::collections::HashMap;
use std::rc::Rc;

/// Values here are strings, numbers, booleans and arrays, and `+` and `/` of them and of constants.
fn eval(e: &Expr, consts: &HashMap<String, Value>) -> Result<Value, String> {
    Ok(match &e.kind {
        ExprKind::Str(s) => Value::Str(s.clone()),
        ExprKind::Num(n) => Value::Int(*n),
        ExprKind::Bool(b) => Value::Bool(*b),
        ExprKind::Id(n) => consts.get(n).cloned().ok_or_else(|| format!("unknown constant `{n}`"))?,
        ExprKind::Array(a) => Value::Array(Rc::new(a.iter().map(|e| eval(e, consts)).collect::<Result<_, _>>()?)),
        ExprKind::Bin(op, l, r) => match (op, eval(l, consts)?, eval(r, consts)?) {
            (BinOp::Div, Value::Str(a), Value::Str(b)) => join(&a, &b).into(),
            (BinOp::Add, Value::Str(a), Value::Str(b)) => format!("{a}{b}").into(),
            (BinOp::Add, Value::Array(a), Value::Array(b)) => Value::Array(Rc::new(a.iter().chain(&*b).cloned().collect())),
            (BinOp::Add, Value::Array(a), b) => Value::Array(Rc::new(a.iter().cloned().chain([b]).collect())),
            _ => return Err("only `+` and `/` of strings and arrays work here".into()),
        },
        _ => return Err("only strings, numbers, booleans and arrays work here".into()),
    })
}

fn text(v: &Value) -> String {
    match v {
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(|v| v.display(false)).collect();
            crate::options::encode_array_opt(&items)
        }
        v => v.display(false),
    }
}

/// A name, and the lines with values: their number, name and text.
type Section = (String, Vec<(u32, String, String)>);

fn sections(path: &str) -> Result<Vec<Section>, String> {
    let mut sections: Vec<Section> = Vec::new();
    for (n, line) in read(path)?.lines().enumerate() {
        let (n, line) = (n as u32 + 1, line.trim());
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')).filter(|s| !s.contains('=')) {
            sections.push((s.trim().to_string(), vec![]));
        } else if let (Some((k, v)), Some((_, rows))) = (line.split_once('='), sections.last_mut()) {
            rows.push((n, k.trim().to_string(), v.trim().to_string()));
        } else {
            return Err(format!("{path}:{n}: expected `name = value` in a [section]"));
        }
    }
    Ok(sections)
}

/// The profile that this one starts from: `inherits` in its section `[profile]`.
pub fn inherits(path: &str) -> Result<Option<String>, String> {
    let mut found = None;
    for (n, k, v) in sections(path)?.into_iter().filter(|(s, _)| s == "profile").flat_map(|(_, rows)| rows) {
        if k != "inherits" {
            return Err(format!("{path}:{n}: [profile] only has `inherits`, not `{k}`"));
        }
        let v = parse::parse_expr(&v).map_err(|e| e.msg).and_then(|e| eval(&e, &HashMap::new()));
        match v.map_err(|e| format!("{path}:{n}: {e}"))? {
            Value::Str(s) => found = Some(s.to_string()),
            _ => return Err(format!("{path}:{n}: `inherits` is the name of one profile, in quotes")),
        }
    }
    Ok(found)
}

/// What the file sets counts more than what was given before.
pub fn load(i: &mut Interp, path: &str, is_profile: bool) -> Result<(), String> {
    let mut sections = sections(path)?;
    i.regen.push(path.to_string());
    let mut consts: HashMap<String, Value> = HashMap::new();
    consts.insert("DIRNAME".into(), dirname(path).into());
    consts.insert("GLOBAL_SOURCE_ROOT".into(), i.src.as_str().into());
    let mut options = HashMap::new();
    // Constants first, as they may come after what uses them.
    sections.sort_by_key(|(s, _)| s != "constants");
    for (section, rows) in sections {
        for (n, k, v) in rows {
            let v = parse::parse_expr(&v)
                .map_err(|e| e.msg)
                .and_then(|e| eval(&e, &consts))
                .map_err(|e| format!("{path}:{n}: {e}"))?;
            let list = || v.flatten().iter().map(|v| v.display(false)).collect::<Vec<_>>();
            match section.as_str() {
                "constants" => {
                    consts.insert(k, v);
                }
                "binaries" => {
                    let k = if k == "pkgconfig" { "pkg-config".to_string() } else { k };
                    i.binaries.insert(k, list());
                }
                "properties" => {
                    i.properties.insert(k, v);
                }
                "built-in options" | "project options" => {
                    options.insert(k, text(&v));
                }
                "host_machine" => {
                    let mut m: Machine = (*i.machine).clone();
                    let v = text(&v);
                    match k.as_str() {
                        "system" => m.system = v,
                        "cpu_family" => m.cpu_family = v,
                        "cpu" => m.cpu = v,
                        "endian" => m.endian = v,
                        _ => {}
                    }
                    i.machine = Rc::new(m);
                }
                s if s.ends_with(":project options") => {
                    let sub = s.trim_end_matches(":project options");
                    options.insert(format!("{sub}:{k}"), text(&v));
                }
                // The machine a compiler builds for only matters for compilers.
                "target_machine" | "paths" | "cmake" => {}
                "profile" if is_profile => {}
                "profile" => return Err(format!("{path}:{n}: only profiles have a section [profile]")),
                s => return Err(format!("{path}: Kaon doesn't know the section [{s}]")),
            }
        }
    }
    i.opts.give(options);
    Ok(())
}
