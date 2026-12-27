//! Build options: the built-in ones, and those of `kaon.options` or `meson.options`.

use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, PartialEq)]
pub enum OptValue {
    Str(String),
    Bool(bool),
    Int(i64),
    Array(Vec<String>),
    /// `enabled`, `disabled` or `auto`.
    Feature(String),
}

#[derive(Clone, Debug)]
pub enum OptKind {
    Str,
    Bool,
    Int(Option<i64>, Option<i64>),
    Combo(Vec<String>),
    Array(Option<Vec<String>>),
    Feature,
}

#[derive(Clone, Debug)]
pub struct Opt {
    pub kind: OptKind,
    pub value: OptValue,
    pub description: String,
    pub project: bool,
    /// In a subproject: takes the value of the main project's option of this name.
    pub yields: bool,
}

impl OptValue {
    pub fn to_text(&self) -> String {
        match self {
            OptValue::Str(s) | OptValue::Feature(s) => s.clone(),
            OptValue::Bool(b) => b.to_string(),
            OptValue::Int(i) => i.to_string(),
            OptValue::Array(a) => a.join(","),
        }
    }
}

/// Encodes an array option so commas and quotes inside elements survive round-tripping.
pub fn encode_array_opt(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push('\'');
        for ch in item.chars() {
            if ch == '\\' || ch == '\'' {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('\'');
    }
    out.push(']');
    out
}

fn parse_array_opt(text: &str) -> Result<Vec<String>, String> {
    let trimmed = text.trim();
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return Ok(text.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect());
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut saw_quote = false;
    let mut escaped = false;
    let push = |items: &mut Vec<String>, cur: &mut String, saw_quote: &mut bool| {
        let s = if *saw_quote { std::mem::take(cur) } else { cur.trim().to_string() };
        cur.clear();
        *saw_quote = false;
        if !s.is_empty() {
            items.push(s);
        }
    };
    for c in inner.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => match c {
                '\\' => escaped = true,
                _ if c == q => quote = None,
                _ => cur.push(c),
            },
            None => match c {
                '\'' | '"' => {
                    if !saw_quote && cur.trim().is_empty() {
                        cur.clear();
                    }
                    quote = Some(c);
                    saw_quote = true;
                }
                '\\' => escaped = true,
                ',' => push(&mut items, &mut cur, &mut saw_quote),
                c if saw_quote && c.is_whitespace() => {}
                _ => cur.push(c),
            },
        }
    }
    if escaped {
        return Err("trailing escape in array option".into());
    }
    if quote.is_some() {
        return Err("unterminated quote in array option".into());
    }
    push(&mut items, &mut cur, &mut saw_quote);
    Ok(items)
}

impl Opt {
    /// Checks and converts text, as given with `-Dname=text`.
    pub fn parse(&self, name: &str, text: &str) -> Result<OptValue, String> {
        let bad = |what: &str| format!("option `{name}`: `{text}` is not {what}");
        Ok(match &self.kind {
            OptKind::Str => OptValue::Str(text.to_string()),
            OptKind::Bool => match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" => OptValue::Bool(true),
                "false" | "no" | "off" => OptValue::Bool(false),
                _ => return Err(bad("true or false")),
            },
            OptKind::Int(min, max) => {
                let i: i64 = text.parse().map_err(|_| bad("a number"))?;
                if min.is_some_and(|m| i < m) || max.is_some_and(|m| i > m) {
                    return Err(bad("in the allowed range"));
                }
                OptValue::Int(i)
            }
            OptKind::Combo(choices) => {
                if !choices.iter().any(|c| c == text) {
                    return Err(bad(&format!("one of {}", choices.join(", "))));
                }
                OptValue::Str(text.to_string())
            }
            OptKind::Feature => match text {
                "enabled" | "disabled" | "auto" => OptValue::Feature(text.to_string()),
                "true" | "yes" | "on" => OptValue::Feature("enabled".into()),
                "false" | "no" | "off" => OptValue::Feature("disabled".into()),
                _ => return Err(bad("enabled, disabled or auto")),
            },
            OptKind::Array(choices) => {
                let items = parse_array_opt(text).map_err(|e| format!("option `{name}`: {e}"))?;
                if let Some(c) = choices
                    && let Some(i) = items.iter().find(|i| !c.contains(i))
                {
                    return Err(format!("option `{name}`: `{i}` is not one of {}", c.join(", ")));
                }
                OptValue::Array(items)
            }
        })
    }
}

#[derive(Default, Clone)]
pub struct Options {
    /// Options of a subproject are named `subproject:option`.
    pub all: BTreeMap<String, Opt>,
    /// Values given on the command line or in machine files, and by `default_options`.
    pub given: HashMap<String, String>,
    pub defaults: HashMap<String, String>,
}

/// A build type sets these, so their values from before it was given don't count any more.
pub fn replaced_by(buildtype: Option<&String>) -> &'static [&'static str] {
    if buildtype.is_some_and(|b| b != "custom") { &["debug", "optimization"] } else { &[] }
}

fn combo(choices: &[&str]) -> OptKind {
    OptKind::Combo(choices.iter().map(|s| s.to_string()).collect())
}

impl Options {
    pub fn new() -> Self {
        let mut o = Options::default();
        let text = |s: &str| OptValue::Str(s.to_string());
        let list = || (OptKind::Array(None), OptValue::Array(vec![]));
        let mut add = |name: &str, (kind, value): (OptKind, OptValue), description: &str| {
            let opt = Opt { kind, value, description: description.to_string(), project: false, yields: false };
            o.all.insert(name.to_string(), opt);
        };
        let flag = |b: bool| (OptKind::Bool, OptValue::Bool(b));
        add(
            "buildtype",
            (combo(&["plain", "debug", "debugoptimized", "release", "minsize", "custom"]), text("debug")),
            "Sets `debug` and `optimization`",
        );
        add("debug", flag(true), "Debug information");
        add("optimization", (combo(&["plain", "0", "g", "1", "2", "3", "s"]), text("0")), "Optimization level");
        add(
            "warning_level",
            (combo(&["0", "1", "2", "3", "everything"]), text("1")),
            "Compiler warnings, 0 for the compiler's own",
        );
        add("werror", flag(false), "Treat warnings as errors");
        add("default_library", (combo(&["shared", "static", "both"]), text("shared")), "What library() builds");
        add("auto_features", (OptKind::Feature, OptValue::Feature("auto".into())), "Value of `auto` features");
        add("prefix", (OptKind::Str, text(if cfg!(windows) { "C:/" } else { "/usr/local" })), "Installation prefix");
        add(
            "backend_max_links",
            (OptKind::Int(Some(0), None), OptValue::Int(0)),
            "Links that may run at the same time, 0 for no limit",
        );
        add("b_lto", flag(false), "Link-time optimization");
        add(
            "b_lto_mode",
            (combo(&["default", "thin", "full"]), text("default")),
            "Kind of link-time optimization. The default is thin with xclang, full with others",
        );
        add("b_target", (OptKind::Str, text("")), "What to build for with xclang, such as aarch64-unknown-linux-musl");
        add(
            "b_stdlib",
            (combo(&["default", "platform"]), text("default")),
            "C++ standard library: default (the compiler's own) or platform (the system's)",
        );
        add("b_symbols", flag(false), "Debug symbols in files of their own: GSYM, and for macOS also dSYM");
        add(
            "b_pgo",
            (combo(&["off", "generate", "use", "auto"]), text("off")),
            "Profile-guided optimization (Clang and Rust)",
        );
        add(
            "b_pgo_dir",
            (OptKind::Str, text("")),
            "Folder for PGO profiles (defaults to a sibling folder named after the target)",
        );
        add(
            "b_runtimes",
            (combo(&["prebuilt", "source"]), text("prebuilt")),
            "C++ runtime libraries: prebuilt or built from xclang's source",
        );
        add(
            "b_libcxx_hardening",
            (combo(&["none", "fast", "extensive", "debug"]), text("none")),
            "libc++ hardening mode when b_runtimes=source",
        );
        add(
            "b_libcxx_abi",
            (combo(&["default", "unstable"]), text("default")),
            "libc++ ABI version when b_runtimes=source",
        );
        add("b_ndebug", (combo(&["true", "false", "if-release"]), text("false")), "Disable asserts");
        add("b_pie", flag(false), "Position-independent executables");
        add("b_staticpic", flag(true), "Position-independent static libraries");
        add("b_pch", flag(true), "Precompiled headers");
        add("b_sanitize", list(), "Sanitizers");
        add("b_asneeded", flag(true), "Link with --as-needed");
        add("b_lundef", flag(true), "Link with --no-undefined");
        add("b_colorout", (combo(&["auto", "always", "never"]), text("always")), "Colored compiler messages");
        for l in crate::toolchain::LANGS {
            add(&format!("{l}_args"), list(), "Extra compiler arguments");
            add(&format!("{l}_link_args"), list(), "Extra linker arguments");
            add(&format!("{l}_std"), (OptKind::Str, text("none")), "Language standard");
        }
        add("rust_args", list(), "Extra arguments for rustc");
        add("rust_link_args", list(), "Extra linker arguments for Rust programs and shared libraries");
        add("rust_std", (combo(&["none", "2015", "2018", "2021", "2024"]), text("none")), "Rust edition");
        add("rust_panic", (combo(&["none", "unwind", "abort"]), text("none")), "What a panic does");
        add("rust_overflow_checks", flag(false), "Check for integer overflows at run time");
        add("rust_codegen_units", (OptKind::Int(Some(0), None), OptValue::Int(0)), "Parts a crate is compiled in");
        add("rust_dynamic_std", flag(false), "Use the shared version of Rust's standard library");
        // Kaon doesn't install, but projects ask for these folders, for example to put them in a header.
        for (name, dir) in [
            ("bindir", "bin"),
            ("datadir", "share"),
            ("includedir", "include"),
            ("infodir", "share/info"),
            ("libdir", "lib"),
            ("libexecdir", "libexec"),
            ("localedir", "share/locale"),
            ("localstatedir", "var"),
            ("mandir", "share/man"),
            ("sbindir", "sbin"),
            ("sharedstatedir", "com"),
            ("sysconfdir", "etc"),
        ] {
            add(name, (OptKind::Str, text(dir)), "Installation folder");
        }
        add("cpp_eh", (combo(&["none", "default"]), text("default")), "C++ exceptions");
        add("cpp_rtti", flag(true), "C++ run-time type information");
        add("unity", (combo(&["on", "off", "subprojects", "smart"]), text("off")), "Unity build (smart = PGBO git-aware)");
        add("unity_size", (OptKind::Int(Some(1), None), OptValue::Int(4)), "Unity block size");
        o
    }

    /// Sets an option's value, from the command line, a machine file or `default_options`.
    pub fn set(&mut self, name: &str, text: &str) -> Result<(), String> {
        let opt = self.all.get(name).ok_or_else(|| format!("unknown option `{name}`"))?;
        let value = opt.parse(name, text)?;
        self.all.get_mut(name).unwrap().value = value;
        if name == "buildtype" {
            let (debug, opt) = match text {
                "plain" => ("false", "plain"),
                "debug" => ("true", "0"),
                "debugoptimized" => ("true", "2"),
                "release" => ("false", "3"),
                "minsize" => ("true", "s"),
                _ => return Ok(()),
            };
            self.set("debug", debug)?;
            self.set("optimization", opt)?;
        }
        Ok(())
    }

    /// Applies `values`, `buildtype` first as the others override it.
    pub fn set_all(&mut self, values: &HashMap<String, String>, only: impl Fn(&str) -> bool) -> Result<(), String> {
        let mut names: Vec<_> = values.keys().filter(|n| only(n)).collect();
        names.sort_by_key(|n| (*n != "buildtype", n.to_string()));
        for n in names {
            self.set(n, &values[n])?;
        }
        Ok(())
    }

    /// Adds values that count more than those given before.
    pub fn give(&mut self, new: HashMap<String, String>) {
        for k in replaced_by(new.get("buildtype")) {
            self.given.remove(*k);
        }
        self.given.extend(new);
    }

    pub fn text(&self, name: &str) -> String {
        self.all.get(name).map(|o| o.value.to_text()).unwrap_or_default()
    }

    pub fn list(&self, name: &str) -> Vec<String> {
        match self.all.get(name).map(|o| &o.value) {
            Some(OptValue::Array(a)) => a.clone(),
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buildtype_comes_first() {
        let mut o = Options::new();
        let v = [("optimization", "2"), ("buildtype", "release"), ("b_sanitize", "['address', 'undefined']")];
        let v = v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        o.set_all(&v, |_| true).unwrap();
        assert_eq!((o.text("optimization"), o.text("debug")), ("2".into(), "false".into()));
        assert_eq!(o.list("b_sanitize"), ["address", "undefined"]);
        assert!(o.set("optimization", "9").is_err());
        assert!(o.set("nope", "1").is_err());
    }

    #[test]
    fn a_later_build_type_counts() {
        let mut o = Options::new();
        let map = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<HashMap<_, _>>();
        for (new, expected) in [
            (&[("optimization", "0"), ("debug", "true")][..], ("0", "true")),
            (&[("buildtype", "release")], ("3", "false")),
            (&[("debug", "true")], ("3", "true")),
            (&[("buildtype", "custom")], ("3", "true")),
            (&[("buildtype", "minsize"), ("debug", "false")], ("s", "false")),
        ] {
            o.give(map(new));
            let mut now = Options::new();
            // `custom` keeps what was there.
            now.set_all(&map(&[("buildtype", "release")]), |_| true).unwrap();
            now.set_all(&o.given, |_| true).unwrap();
            assert_eq!((now.text("optimization").as_str(), now.text("debug").as_str()), expected, "{new:?}");
        }
    }
}
