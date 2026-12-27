//! First-class C++20/23 module scanner and topological BMI graph builder (zero external deps).
//!
//! Scans C++ module interface units (`.ixx`, `.cppm`, `.ccm`, `.cxxm`, `.mxx`) and implementation
//! units for `export module`, `module`, `export import`, and `import` declarations while properly
//! skipping `//` comments, `/* ... */` block comments, string/char literals, raw string literals,
//! and preprocessor lines.

use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleScan {
    /// Module name exported by this TU (e.g. `"math"` or `"math:vec"`).
    pub provides: Option<String>,
    /// Named modules / partitions imported by this TU (excluding `<header>` / `"header"`).
    pub requires: Vec<String>,
    /// True if the file begins a global module fragment (`module;`) or declares a module.
    pub is_module_unit: bool,
}

/// Returns true if a file extension is a dedicated C++20/23 module interface extension.
pub fn is_module_interface_ext(path: &str) -> bool {
    matches!(
        crate::util::ext(path).to_ascii_lowercase().as_str(),
        "ixx" | "cppm" | "ccm" | "cxxm" | "mxx"
    )
}

/// Scans C++ source text for C++20/23 module declarations and imports.
pub fn scan_cpp_module(src: &str) -> ModuleScan {
    let mut scan = ModuleScan::default();
    let tokens = tokenize_cpp(src);
    let mut i = 0;
    let mut current_primary: Option<String> = None;

    while i < tokens.len() {
        match tokens[i].as_str() {
            "export" => {
                if tokens.get(i + 1).map(String::as_str) == Some("module") {
                    i += 2;
                    if let Some((name, next)) = parse_module_name(&tokens, i, current_primary.as_deref()) {
                        scan.is_module_unit = true;
                        if let Some((prim, _)) = name.split_once(':') {
                            current_primary = Some(prim.to_string());
                        } else {
                            current_primary = Some(name.clone());
                        }
                        scan.provides = Some(name);
                        i = next;
                        continue;
                    }
                } else if tokens.get(i + 1).map(String::as_str) == Some("import") {
                    i += 2;
                    if let Some((name, next)) = parse_module_name(&tokens, i, current_primary.as_deref()) {
                        scan.is_module_unit = true;
                        scan.requires.push(name);
                        i = next;
                        continue;
                    }
                }
            }
            "module" => {
                // `module;` (global module fragment) or `module Foo;` (module implementation unit)
                if tokens.get(i + 1).map(String::as_str) == Some(";") {
                    scan.is_module_unit = true;
                    i += 2;
                    continue;
                }
                if tokens.get(i + 1).map(String::as_str) == Some(":")
                    && tokens.get(i + 2).map(String::as_str) == Some("private")
                {
                    // `module : private;`
                    scan.is_module_unit = true;
                    i += 3;
                    continue;
                }
                if let Some((name, next)) = parse_module_name(&tokens, i + 1, current_primary.as_deref()) {
                    scan.is_module_unit = true;
                    let prim = name.split(':').next().unwrap_or(&name).to_string();
                    current_primary = Some(prim.clone());
                    // Implementation unit implicitly depends on its primary module interface.
                    if scan.provides.is_none() {
                        scan.requires.push(name);
                    }
                    i = next;
                    continue;
                }
            }
            "import" => {
                if let Some((name, next)) = parse_module_name(&tokens, i + 1, current_primary.as_deref()) {
                    scan.is_module_unit = true;
                    scan.requires.push(name);
                    i = next;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }

    scan.requires.sort();
    scan.requires.dedup();
    if let Some(ref p) = scan.provides {
        scan.requires.retain(|r| r != p);
    }
    scan
}

fn parse_module_name(tokens: &[String], mut i: usize, primary: Option<&str>) -> Option<(String, usize)> {
    // Skip header-unit imports (`import <vector>;` or `import "foo.h";`)
    let first = tokens.get(i)?;
    if first == "<" || first.starts_with('"') || first == ";" {
        return None;
    }
    let mut name = String::new();
    if first == ":" {
        // Partition import `import :part;`
        let prim = primary?;
        name.push_str(prim);
        name.push(':');
        i += 1;
    }
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == ";" || t == "[" {
            // Skip optional attributes `[[...]]` until `;`
            while i < tokens.len() && tokens[i] != ";" {
                i += 1;
            }
            if i < tokens.len() && tokens[i] == ";" {
                i += 1;
            }
            return if name.is_empty() { None } else { Some((name, i)) };
        }
        if t == "." || t == ":" || is_ident(t) {
            name.push_str(t);
            i += 1;
        } else {
            return None;
        }
    }
    None
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_ascii_alphabetic() || first == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Lightweight C++ tokenizer that strips comments, strings, raw strings, and `#` directives.
fn tokenize_cpp(src: &str) -> Vec<String> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line_start = true;

    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Preprocessor line
        if line_start && c == b'#' {
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'\n' {
                    i += 2;
                    continue;
                }
                if b[i] == b'\\' && i + 2 < b.len() && b[i + 1] == b'\r' && b[i + 2] == b'\n' {
                    i += 3;
                    continue;
                }
                if b[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            continue;
        }
        line_start = false;

        // Line comment
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        // Raw string literal R"delim(...)delim"
        if c == b'R' && i + 1 < b.len() && b[i + 1] == b'"' {
            i += 2;
            let dstart = i;
            while i < b.len() && b[i] != b'(' && b[i] != b'\n' {
                i += 1;
            }
            let delim = &b[dstart..i];
            if i < b.len() && b[i] == b'(' {
                i += 1;
                while i < b.len() {
                    if b[i] == b')' && i + 1 + delim.len() < b.len() && &b[i + 1..i + 1 + delim.len()] == delim && b[i + 1 + delim.len()] == b'"' {
                        i += 2 + delim.len();
                        break;
                    }
                    i += 1;
                }
            }
            out.push("\"\"".into());
            continue;
        }
        // Numeric literal (including C++14 digit separators like `1'000`, `0xFF'FF`)
        if c.is_ascii_digit() {
            i += 1;
            while i < b.len() {
                if b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.' {
                    i += 1;
                } else if b[i] == b'\'' && i + 1 < b.len() && b[i + 1].is_ascii_alphanumeric() {
                    i += 2;
                } else {
                    break;
                }
            }
            continue;
        }
        // Normal string or char literal
        if c == b'"' || c == b'\'' {
            let q = c;
            i += 1;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < b.len() {
                i += 1;
            }
            out.push(if q == b'"' { "\"\"".into() } else { "''".into() });
            continue;
        }
        // Identifier
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(src[start..i].to_string());
            continue;
        }
        // Punctuation tokens relevant to module syntax
        if matches!(c, b';' | b':' | b'.' | b'<' | b'>' | b'[' | b']') {
            out.push((c as char).to_string());
        }
        i += 1;
    }
    out
}

/// Resolved module dependency graph for a C++ target.
#[derive(Clone, Debug, Default)]
pub struct ModuleGraph {
    /// Module name -> source file path that provides it.
    pub providers: BTreeMap<String, String>,
    /// Source file path -> scan result.
    pub scans: HashMap<String, ModuleScan>,
    /// Topologically sorted module interface source paths (dependencies before dependents).
    pub topo_interfaces: Vec<String>,
}

impl ModuleGraph {
    /// The modules that a source needs, also those that only its modules import: Clang wants to be told about all.
    pub fn all_requires(&self, source: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        let mut next = vec![source];
        while let Some(s) = next.pop() {
            for name in self.scans.get(s).into_iter().flat_map(|s| &s.requires) {
                if !found.contains(name) {
                    found.push(name.clone());
                    next.extend(self.providers.get(name).map(String::as_str));
                }
            }
        }
        found.sort();
        found
    }

    /// Levelizes module interface units into parallel compilation waves (`wave 0`, `wave 1`, ...)
    /// where every module in wave `k` only imports modules from waves `< k`, along with ready-to-run
    /// `clang++ -std=c++23 --precompile` arguments.
    pub fn plan_waves(&self, pcm_dir: &str) -> Vec<Vec<ModuleWaveItem>> {
        let mut depth: HashMap<String, usize> = HashMap::new();
        for src in &self.topo_interfaces {
            let mut d = 0usize;
            if let Some(sc) = self.scans.get(src) {
                for req in &sc.requires {
                    if let Some(prov) = self.providers.get(req) {
                        if let Some(&pd) = depth.get(prov) {
                            d = d.max(pd + 1);
                        }
                    }
                }
            }
            depth.insert(src.clone(), d);
        }
        let max_d = depth.values().copied().max().unwrap_or(0);
        let mut waves: Vec<Vec<ModuleWaveItem>> = if self.topo_interfaces.is_empty() {
            Vec::new()
        } else {
            vec![Vec::new(); max_d + 1]
        };
        let pcm_for = |m: &str| format!("{pcm_dir}/{}.pcm", m.replace(':', "_").replace('.', "_"));
        for src in &self.topo_interfaces {
            let w = depth[src];
            let mod_name = self.scans.get(src).and_then(|s| s.provides.clone()).unwrap_or_default();
            let reqs = self.all_requires(src);
            let pcm_out = pcm_for(&mod_name);
            let mut flags = vec![
                "clang++".to_string(),
                "-std=c++23".to_string(),
                "--precompile".to_string(),
                "-x".to_string(),
                "c++-module".to_string(),
            ];
            for r in &reqs {
                flags.push(format!("-fmodule-file={r}={}", pcm_for(r)));
            }
            flags.push(src.clone());
            flags.push("-o".to_string());
            flags.push(pcm_out.clone());
            waves[w].push(ModuleWaveItem {
                module: mod_name,
                source: src.clone(),
                pcm: pcm_out,
                requires: reqs,
                command: flags.join(" "),
            });
        }
        for wave in &mut waves {
            wave.sort_by(|a, b| a.module.cmp(&b.module));
        }
        waves
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleWaveItem {
    pub module: String,
    pub source: String,
    pub pcm: String,
    pub requires: Vec<String>,
    pub command: String,
}

/// Builds a topological C++20/23 module graph from a list of `(rel_or_key, abs_disk_path)` sources.
pub fn analyze_target_modules(sources: &[(String, String)]) -> Result<ModuleGraph, String> {
    let mut mg = ModuleGraph::default();
    for (key, disk_path) in sources {
        let Ok(text) = std::fs::read_to_string(disk_path) else { continue };
        let scan = scan_cpp_module(&text);
        if scan.is_module_unit || is_module_interface_ext(disk_path) {
            if let Some(ref mod_name) = scan.provides {
                if let Some(prev) = mg.providers.insert(mod_name.clone(), key.clone()) {
                    return Err(format!("duplicate C++ module `{mod_name}` provided by `{prev}` and `{key}`"));
                }
            }
            mg.scans.insert(key.clone(), scan);
        }
    }

    // Topological sort of module interface units (Kahn's algorithm).
    let iface_keys: Vec<String> = mg.providers.values().cloned().collect();
    let iface_set: HashSet<&String> = iface_keys.iter().collect();
    let mut in_deg: HashMap<String, usize> = iface_keys.iter().map(|k| (k.clone(), 0)).collect();
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();

    for k in &iface_keys {
        if let Some(sc) = mg.scans.get(k) {
            for req in &sc.requires {
                if let Some(prov) = mg.providers.get(req) {
                    if iface_set.contains(prov) && prov != k {
                        adj.entry(prov.clone()).or_default().push(k.clone());
                        *in_deg.entry(k.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    let mut q: Vec<String> = in_deg.iter().filter(|(_, d)| **d == 0).map(|(k, _)| k.clone()).collect();
    q.sort();
    while let Some(u) = q.pop() {
        mg.topo_interfaces.push(u.clone());
        if let Some(vs) = adj.get(&u) {
            for v in vs {
                if let Some(d) = in_deg.get_mut(v) {
                    *d -= 1;
                    if *d == 0 {
                        q.push(v.clone());
                    }
                }
            }
        }
    }
    if mg.topo_interfaces.len() != iface_keys.len() {
        return Err("cyclic C++20/23 module import detected".into());
    }
    Ok(mg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_exports_imports_partitions_and_skips_comments() {
        let code = r#"
// export module fake;
/* import ignored; */
module;
#include <vector>
export module engine.math:vec;
import <cmath>;
import "local.h";
import :scalar;
export import engine.core;
const char* s = "import not_a_module;";
const char* r = R"xyz(export module raw_fake;)xyz";
"#;
        let sc = scan_cpp_module(code);
        assert!(sc.is_module_unit);
        assert_eq!(sc.provides.as_deref(), Some("engine.math:vec"));
        assert_eq!(sc.requires, vec!["engine.core", "engine.math:scalar"]);
    }

    #[test]
    fn detects_module_cycles_and_topological_order() {
        let dir = crate::util::slashes(&std::env::temp_dir().join(format!("kaon-mod-test-{}", std::process::id())).to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
        crate::util::mkdir(&dir).unwrap();
        let a = format!("{dir}/a.cppm");
        let b = format!("{dir}/b.cppm");
        std::fs::write(&a, "export module a;\n").unwrap();
        std::fs::write(&b, "export module b;\nimport a;\n").unwrap();
        let g = analyze_target_modules(&[("a.cppm".into(), a.clone()), ("b.cppm".into(), b.clone())]).unwrap();
        assert_eq!(g.topo_interfaces, vec!["a.cppm", "b.cppm"]);
        let waves = g.plan_waves("build/pcm");
        assert_eq!(waves.len(), 2);
        assert_eq!(waves[0][0].module, "a");
        assert_eq!(waves[1][0].module, "b");
        assert!(waves[1][0].command.contains("-fmodule-file=a=build/pcm/a.pcm"));

        // Now introduce a cycle.
        std::fs::write(&a, "export module a;\nimport b;\n").unwrap();
        assert!(analyze_target_modules(&[("a.cppm".into(), a), ("b.cppm".into(), b)]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
