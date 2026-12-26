//! Build profiles: sets of options with a name. A few are built in, and a project has its own in `profiles/NAME.ini`,
//! which can start from another one.

use crate::interp::Interp;
use crate::util::*;
use crate::{machine_file, paint};

struct BuiltIn {
    name: &'static str,
    description: &'static str,
    options: &'static [(&'static str, &'static str)],
}

const BUILT_IN: &[BuiltIn] = &[
    BuiltIn { name: "debug", description: "to find mistakes: not optimized", options: &[("buildtype", "debug")] },
    BuiltIn {
        name: "release",
        description: "for users: optimized, without asserts",
        options: &[("buildtype", "release"), ("b_ndebug", "true")],
    },
    BuiltIn {
        name: "profiling",
        description: "optimized, with what profilers need to name functions",
        options: &[("buildtype", "debugoptimized"), ("b_ndebug", "true")],
    },
    BuiltIn {
        name: "minsize",
        description: "small programs, without asserts",
        options: &[("buildtype", "minsize"), ("debug", "false"), ("b_ndebug", "true")],
    },
    BuiltIn {
        name: "sanitize",
        description: "finds wrong use of memory and undefined behaviour at run time",
        // Shared libraries only find the sanitizer in the program that uses them.
        options: &[("buildtype", "debug"), ("optimization", "1"), ("b_sanitize", "address,undefined"), ("b_lundef", "false")],
    },
];

/// One of the sets of options that make up a profile.
pub enum Layer {
    BuiltIn(&'static str),
    File(String),
}

impl Layer {
    pub fn name(&self) -> &str {
        match self {
            Layer::BuiltIn(n) => n,
            Layer::File(f) => f,
        }
    }

    pub fn apply(&self, i: &mut Interp) -> Result<(), String> {
        match self {
            Layer::File(f) => machine_file::load(i, f, true),
            Layer::BuiltIn(n) => {
                let new = built_in(n).into_iter().flat_map(|b| b.options).map(|(k, v)| (k.to_string(), v.to_string()));
                i.opts.give(new.collect());
                Ok(())
            }
        }
    }
}

fn built_in(name: &str) -> Option<&'static BuiltIn> {
    BUILT_IN.iter().find(|b| b.name == name)
}

/// The names of the files in `profiles`.
fn own(src: &str) -> Vec<String> {
    let files = std::fs::read_dir(join(src, "profiles")).into_iter().flatten().flatten();
    let mut names: Vec<String> =
        files.filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".ini").map(String::from)).collect();
    names.sort();
    names
}

fn file_of(src: &str, name: &str) -> Option<String> {
    // Without an ending, a file in the project's folder that has the name of a built-in profile is something else.
    let as_written = built_in(name).is_none().then(|| name.to_string());
    let tries = as_written.into_iter().chain([format!("{name}.ini"), format!("profiles/{name}.ini")]);
    tries.map(|t| join(src, &t)).find(|p| is_file(p))
}

/// What the profile is made of. What comes later counts more.
pub fn layers(src: &str, name: &str) -> Result<Vec<Layer>, String> {
    let mut found: Vec<Layer> = Vec::new();
    let mut next = Some(name.to_string());
    while let Some(name) = next.take() {
        let file = file_of(src, &name);
        let used = file.as_ref().is_some_and(|f| found.iter().any(|l| l.name() == f));
        // A file can have the name of a built-in one, and start from that.
        if let Some(f) = file.filter(|_| !used) {
            next = machine_file::inherits(&f)?;
            found.push(Layer::File(f));
        } else if let Some(b) = built_in(&name) {
            found.push(Layer::BuiltIn(b.name));
        } else if used {
            return Err(format!("the profile `{name}` starts from itself"));
        } else {
            let mut known: Vec<String> = BUILT_IN.iter().map(|b| b.name.to_string()).chain(own(src)).collect();
            known.sort();
            known.dedup();
            return Err(format!("no profile `{name}`: there is {}", known.join(", ")));
        }
    }
    found.reverse();
    Ok(found)
}

/// The names of the layers, or nothing if one is missing.
pub fn layer_names(src: &str, profile: Option<&String>) -> Vec<String> {
    let layers = profile.and_then(|p| layers(src, p).ok()).unwrap_or_default();
    layers.iter().map(|l| l.name().to_string()).collect()
}

/// `kaon profiles`
pub fn list(args: &[String]) -> Result<u8, String> {
    if let Some(a) = args.first() {
        return Err(format!("profiles: unknown argument {a}"));
    }
    let src = crate::project::find_project();
    let own = src.as_deref().map(own).unwrap_or_default();
    println!("{}", paint("Built-in profiles", 1));
    for b in BUILT_IN {
        let replaced = if own.iter().any(|o| o == b.name) { " (replaced by the project's)" } else { "" };
        let options: Vec<String> = b.options.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("  {:<12} {}{replaced}\n  {:<12} {}", b.name, b.description, "", options.join(" "));
    }
    if let Some(src) = src.filter(|_| !own.is_empty()) {
        println!("\n{}", paint("Profiles of this project", 1));
        for name in own {
            match layers(&src, &name) {
                Ok(l) => {
                    let bases: Vec<&str> = l.iter().rev().skip(1).map(|l| stem(l.name())).collect();
                    let from = if bases.is_empty() { String::new() } else { format!(" from {}", bases.join(", ")) };
                    println!("  {name:<12} profiles/{name}.ini{from}");
                }
                Err(e) => println!("  {name:<12} {e}"),
            }
        }
    }
    println!("\nTo use one: kaon profile=NAME, or kaon setup --profile NAME BUILD_FOLDER");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_options_exist() {
        for b in BUILT_IN {
            let mut o = crate::options::Options::new();
            let given = b.options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            o.set_all(&given, |_| true).unwrap();
            for (k, v) in b.options {
                assert_eq!(o.text(k), *v, "{}", b.name);
            }
        }
    }
}
