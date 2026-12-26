//! Zero-dependency LSIF 0.6.0 (Language Server Index Format) emitter for C/C++/ObjC workspaces.
//!
//! Generates spec-compliant LSIF 0.6.0 NDJSON graphs (`metaData`, `project`, `document`, `range`,
//! `resultSet`, `moniker`, `hoverResult`, `definitionResult`, `declarationResult`,
//! `referenceResult`, `documentSymbolResult`, plus `contains`, `next`, `item`, `moniker`, and
//! `textDocument/*` edges) directly from Kaon's parallel `CppWorkspaceIndex`.
//!
//! Usage: `kaon lsif [SOURCE_DIR] [-o dump.lsif | --stdout]`

use crate::cpp_index::{CppSymbol, CppWorkspaceIndex};
use crate::json;
use crate::json::Value as Json;
use crate::lsp::{Columns, PositionEncoding, path_to_uri};
use crate::util::{absolute, is_dir, normalize, slashes};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufWriter, Write};

pub struct LsifStats {
    pub vertices: usize,
    pub edges: usize,
    pub documents: usize,
    pub symbols: usize,
    pub ranges: usize,
}

struct Emitter<'a, W: Write> {
    w: &'a mut W,
    next_id: usize,
    vertices: usize,
    edges: usize,
}

impl<'a, W: Write> Emitter<'a, W> {
    fn new(w: &'a mut W) -> Self {
        Self { w, next_id: 1, vertices: 0, edges: 0 }
    }

    fn alloc(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn vertex(&mut self, label: &str, mut fields: Json) -> Result<usize, String> {
        let id = self.alloc();
        if let Json::Object(ref mut m) = fields {
            m.insert("id".into(), Json::from(id as i64));
            m.insert("type".into(), Json::from("vertex"));
            m.insert("label".into(), Json::from(label));
        }
        writeln!(self.w, "{fields}").map_err(|e| format!("lsif write error: {e}"))?;
        self.vertices += 1;
        Ok(id)
    }

    fn edge(&mut self, label: &str, out_v: usize, in_v: Option<usize>, in_vs: Option<Vec<usize>>, extra: Option<(&str, Json)>) -> Result<usize, String> {
        let id = self.alloc();
        let mut obj = json!({
            "id": id,
            "type": "edge",
            "label": label,
            "outV": out_v
        });
        if let Json::Object(ref mut m) = obj {
            if let Some(iv) = in_v {
                m.insert("inV".into(), Json::from(iv as i64));
            }
            if let Some(ivs) = in_vs {
                m.insert("inVs".into(), Json::Array(ivs.into_iter().map(|v| Json::from(v as i64)).collect()));
            }
            if let Some((k, v)) = extra {
                m.insert(k.into(), v);
            }
        }
        writeln!(self.w, "{obj}").map_err(|e| format!("lsif write error: {e}"))?;
        self.edges += 1;
        Ok(id)
    }

    fn item_edge(&mut self, out_v: usize, in_vs: Vec<usize>, doc_id: usize, property: Option<&str>) -> Result<usize, String> {
        let id = self.alloc();
        let mut obj = json!({
            "id": id,
            "type": "edge",
            "label": "item",
            "outV": out_v,
            "inVs": in_vs.into_iter().map(|v| Json::from(v as i64)).collect::<Vec<Json>>(),
            "shard": doc_id
        });
        if let Json::Object(ref mut m) = obj {
            if let Some(p) = property {
                m.insert("property".into(), Json::from(p));
            }
        }
        writeln!(self.w, "{obj}").map_err(|e| format!("lsif write error: {e}"))?;
        self.edges += 1;
        Ok(id)
    }
}

fn language_id_of(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".c") {
        "c"
    } else if lower.ends_with(".m") {
        "objective-c"
    } else if lower.ends_with(".mm") {
        "objective-cpp"
    } else {
        "cpp"
    }
}

fn format_hover_md(sym: &CppSymbol) -> String {
    let mut md = format!("```cpp\n{}\n```", sym.signature);
    if !sym.doc.is_empty() {
        md.push_str("\n\n");
        md.push_str(&sym.doc);
    }
    md
}

/// Emits a complete LSIF 0.6.0 NDJSON dump for an indexed `CppWorkspaceIndex`.
pub fn emit_lsif<W: Write>(ws: &CppWorkspaceIndex, writer: &mut W) -> Result<LsifStats, String> {
    let mut em = Emitter::new(writer);

    // 1. metaData vertex (LSIF 0.6.0)
    em.vertex(
        "metaData",
        json!({
            "version": "0.6.0",
            "positionEncoding": "utf-16",
            "projectRoot": path_to_uri(&ws.root),
            "toolInfo": {
                "name": "kaon",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )?;

    // 2. project vertex
    let project_id = em.vertex("project", json!({"kind": "cpp"}))?;

    // 3. document vertices (sorted deterministically)
    let mut doc_paths: Vec<String> = ws.files.keys().cloned().collect();
    doc_paths.sort();

    let mut doc_ids: HashMap<String, usize> = HashMap::new();
    let mut doc_id_list: Vec<usize> = Vec::with_capacity(doc_paths.len());
    let mut doc_ranges: HashMap<String, Vec<usize>> = HashMap::new();

    for p in &doc_paths {
        let did = em.vertex(
            "document",
            json!({
                "uri": path_to_uri(p),
                "languageId": language_id_of(p)
            }),
        )?;
        doc_ids.insert(p.clone(), did);
        doc_id_list.push(did);
        doc_ranges.insert(p.clone(), Vec::new());
    }
    if !doc_id_list.is_empty() {
        em.edge("contains", project_id, None, Some(doc_id_list), None)?;
    }

    // 4. Group symbols by qualified name so definitions, declarations, monikers, hover, and
    //    cross-file references all share one canonical `resultSet`.
    let mut sym_groups: BTreeMap<String, Vec<&CppSymbol>> = BTreeMap::new();
    for p in &doc_paths {
        if let Some(fi) = ws.files.get(p) {
            for sym in &fi.symbols {
                sym_groups.entry(sym.qualified.clone()).or_default().push(sym);
            }
        }
    }

    let mut total_ranges = 0usize;
    let empty_live: HashMap<String, String> = HashMap::new();
    let mut columns = Columns::new(PositionEncoding::Utf16, &empty_live);
    // Deduplicate `(file, line, col, end_col)` range vertices so each span is emitted once.
    let mut range_cache: HashMap<(String, usize, usize, usize), usize> = HashMap::new();

    for (qual, group) in &sym_groups {
        let Some(&primary) = group.iter().find(|s| s.is_definition).or_else(|| group.first()) else {
            continue;
        };

        // resultSet + moniker (LSIF 0.6.0 cross-repo linking)
        let rs_id = em.vertex("resultSet", json!({}))?;
        let moniker_kind = if primary.file.ends_with(".h") || primary.file.ends_with(".hpp") || primary.file.ends_with(".hh") || primary.file.ends_with(".hxx") {
            "export"
        } else {
            "local"
        };
        let moniker_id = em.vertex(
            "moniker",
            json!({
                "scheme": "kaon-cpp",
                "identifier": qual,
                "unique": "workspace",
                "kind": moniker_kind
            }),
        )?;
        em.edge("moniker", rs_id, Some(moniker_id), None, None)?;

        // hoverResult
        let hover_id = em.vertex(
            "hoverResult",
            json!({
                "result": {
                    "contents": {
                        "kind": "markdown",
                        "value": format_hover_md(primary)
                    }
                }
            }),
        )?;
        em.edge("textDocument/hover", rs_id, Some(hover_id), None, None)?;

        // Emit range vertices for definitions & declarations in this group.
        let mut def_by_doc: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut decl_by_doc: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut def_keys: HashMap<(String, usize, usize, usize), ()> = HashMap::new();

        for sym in group {
            let Some(&did) = doc_ids.get(&sym.file) else { continue };
            let rkey = (sym.file.clone(), sym.line, sym.col, sym.end_col);
            let rid = if let Some(&existing) = range_cache.get(&rkey) {
                existing
            } else {
                let r = em.vertex(
                    "range",
                    json!({
                        "start": {"line": sym.line, "character": columns.col(&sym.file, sym.line, sym.col)},
                        "end": {"line": sym.line, "character": columns.col(&sym.file, sym.line, sym.end_col)}
                    }),
                )?;
                range_cache.insert(rkey.clone(), r);
                doc_ranges.entry(sym.file.clone()).or_default().push(r);
                total_ranges += 1;
                em.edge("next", r, Some(rs_id), None, None)?;
                r
            };
            def_keys.insert(rkey, ());
            if sym.is_definition {
                def_by_doc.entry(did).or_default().push(rid);
            } else {
                decl_by_doc.entry(did).or_default().push(rid);
            }
        }

        // definitionResult
        if !def_by_doc.is_empty() {
            let def_res_id = em.vertex("definitionResult", json!({}))?;
            em.edge("textDocument/definition", rs_id, Some(def_res_id), None, None)?;
            for (did, rids) in &def_by_doc {
                em.item_edge(def_res_id, rids.clone(), *did, None)?;
            }
        }

        // declarationResult
        if !decl_by_doc.is_empty() {
            let decl_res_id = em.vertex("declarationResult", json!({}))?;
            em.edge("textDocument/declaration", rs_id, Some(decl_res_id), None, None)?;
            for (did, rids) in &decl_by_doc {
                em.item_edge(decl_res_id, rids.clone(), *did, None)?;
            }
        }

        // referenceResult (definitions + cross-file reference ranges)
        let refs = ws.find_references(&primary.name, &empty_live);
        let mut ref_by_doc: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (f, ln, col, end_col) in refs {
            let Some(&did) = doc_ids.get(&f) else { continue };
            let rkey = (f.clone(), ln, col, end_col);
            if def_keys.contains_key(&rkey) {
                continue;
            }
            let rid = if let Some(&existing) = range_cache.get(&rkey) {
                existing
            } else {
                let r = em.vertex(
                    "range",
                    json!({
                        "start": {"line": ln, "character": columns.col(&f, ln, col)},
                        "end": {"line": ln, "character": columns.col(&f, ln, end_col)}
                    }),
                )?;
                range_cache.insert(rkey, r);
                doc_ranges.entry(f).or_default().push(r);
                total_ranges += 1;
                em.edge("next", r, Some(rs_id), None, None)?;
                r
            };
            ref_by_doc.entry(did).or_default().push(rid);
        }

        let ref_res_id = em.vertex("referenceResult", json!({}))?;
        em.edge("textDocument/references", rs_id, Some(ref_res_id), None, None)?;
        for (did, rids) in &def_by_doc {
            em.item_edge(ref_res_id, rids.clone(), *did, Some("definitions"))?;
        }
        for (did, rids) in &decl_by_doc {
            em.item_edge(ref_res_id, rids.clone(), *did, Some("declarations"))?;
        }
        for (did, rids) in &ref_by_doc {
            em.item_edge(ref_res_id, rids.clone(), *did, Some("references"))?;
        }
    }

    // 5. Per-document `contains` (ranges) and `documentSymbolResult`
    for p in &doc_paths {
        let Some(&did) = doc_ids.get(p) else { continue };
        if let Some(rids) = doc_ranges.get(p) {
            if !rids.is_empty() {
                em.edge("contains", did, None, Some(rids.clone()), None)?;
            }
        }
        if let Some(fi) = ws.files.get(p) {
            let sym_ids: Vec<Json> = fi
                .symbols
                .iter()
                .filter_map(|s| range_cache.get(&(s.file.clone(), s.line, s.col, s.end_col)).copied())
                .map(|id| json!({"id": id}))
                .collect();
            if !sym_ids.is_empty() {
                let ds_id = em.vertex("documentSymbolResult", json!({"result": sym_ids}))?;
                em.edge("textDocument/documentSymbol", did, Some(ds_id), None, None)?;
            }
        }
    }

    em.w.flush().map_err(|e| format!("lsif flush error: {e}"))?;
    Ok(LsifStats {
        vertices: em.vertices,
        edges: em.edges,
        documents: doc_paths.len(),
        symbols: sym_groups.len(),
        ranges: total_ranges,
    })
}

/// `kaon lsif [SOURCE_DIR] [-o FILE | --stdout]`
pub fn lsif_cmd(args: &[String]) -> Result<u8, String> {
    let mut root = absolute(".");
    let mut output_file: Option<String> = Some("dump.lsif".into());
    let mut to_stdout = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-o" || a == "--output" {
            i += 1;
            output_file = Some(args.get(i).ok_or("lsif: -o needs a file path")?.clone());
            to_stdout = false;
        } else if let Some(v) = a.strip_prefix("--output=") {
            output_file = Some(v.to_string());
            to_stdout = false;
        } else if a == "--stdout" || a == "-" {
            to_stdout = true;
            output_file = None;
        } else if a.starts_with('-') {
            return Err(format!("lsif: unknown option {a}"));
        } else {
            root = normalize(&slashes(&absolute(a)));
        }
        i += 1;
    }

    if !is_dir(&root) {
        return Err(format!("lsif: `{root}` is not a directory"));
    }

    let mut ws = CppWorkspaceIndex::new(&root);
    ws.index_workspace();

    let stats = if to_stdout {
        let stdout = std::io::stdout();
        let mut lock = BufWriter::new(stdout.lock());
        emit_lsif(&ws, &mut lock)?
    } else {
        let out_path = output_file.unwrap_or_else(|| "dump.lsif".into());
        let f = File::create(&out_path).map_err(|e| format!("can't create {out_path}: {e}"))?;
        let mut bw = BufWriter::new(f);
        let st = emit_lsif(&ws, &mut bw)?;
        println!(
            "kaon lsif 0.6.0: wrote {out_path} ({} docs, {} symbols, {} ranges, {} vertices, {} edges)",
            st.documents, st.symbols, st.ranges, st.vertices, st.edges
        );
        st
    };

    if to_stdout {
        eprintln!(
            "kaon lsif 0.6.0: {} docs, {} symbols, {} ranges, {} vertices, {} edges",
            stats.documents, stats.symbols, stats.ranges, stats.vertices, stats.edges
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn emits_valid_lsif_0_6_ndjson_graph() {
        let mut ws = CppWorkspaceIndex::new("/proj");
        ws.update_file(
            "/proj/math.hpp",
            "/// Squares x.\nint square(int x);\n",
        );
        ws.update_file(
            "/proj/math.cpp",
            "#include \"math.hpp\"\nint square(int x) { return x * x; }\n",
        );
        let mut buf = Vec::new();
        let stats = emit_lsif(&ws, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), stats.vertices + stats.edges);
        assert!(stats.documents == 2);
        assert!(stats.symbols >= 1);

        let first: Json = json::from_str(lines[0]).unwrap();
        assert_eq!(first["label"].as_str(), Some("metaData"));
        assert_eq!(first["version"].as_str(), Some("0.6.0"));
        assert_eq!(first["toolInfo"]["name"].as_str(), Some("kaon"));

        assert!(text.contains("\"label\":\"moniker\""));
        assert!(text.contains("\"label\":\"hoverResult\""));
        assert!(text.contains("\"label\":\"definitionResult\""));
        assert!(text.contains("\"label\":\"referenceResult\""));
        assert!(text.contains("\"label\":\"documentSymbolResult\""));
    }
}
