//! Checks files in the background, one thread for each client of the language server. Requests are answered at once with
//! what is known, and an edit stops the check of the text before it.

use crate::clang_sema::{MacroInfo, SemaInfo, SemaSymbol, TidyJob, macro_info, tidy_job};
use crate::ide_cli::ModulePlan;
use crate::cpp_index::{Open, OpenFile, file_hash, path_key};
use crate::json::Value as Json;
use crate::live::{self, CheckCmd, Stop};
use crate::lsp::{Columns, PositionEncoding, SharedHub, parse_compiler_diagnostics, uri_to_path, write_lsp_message};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Where messages for a client go, from any thread.
pub type Out = Arc<Mutex<Box<dyn Write + Send>>>;

pub fn send(out: &Out, m: &Json) {
    write_lsp_message(&mut *out.lock().unwrap(), m);
}

/// Waits this long for more edits before it starts.
const PAUSE: Duration = Duration::from_millis(100);

/// What a client can do.
#[derive(Clone, Default)]
pub struct Client {
    pub encoding: PositionEncoding,
    /// It asks for diagnostics, so they aren't sent to it as well.
    pub pulls: bool,
    pub refreshes_diagnostics: bool,
    pub refreshes_hints: bool,
    pub refreshes_tokens: bool,
}

/// A file as the client has it.
#[derive(Clone)]
pub struct Doc {
    pub uri: String,
    pub text: Arc<str>,
    pub roots: Vec<String>,
}

/// The result of the last check of a file, which may have been edited since then.
pub struct Latest {
    text: Arc<str>,
    symbols: Vec<SemaSymbol>,
    pub macros: MacroInfo,
}

impl Latest {
    /// For the file as it is now. What was in lines that changed isn't known.
    pub fn symbols_in(&self, text: &str) -> SemaInfo {
        let moved = live::moved_lines(&self.text, text);
        let symbols = self.symbols.iter().filter_map(|s| Some(SemaSymbol { line: moved(s.line)?, ..s.clone() })).collect();
        SemaInfo { symbols, from_cache: true }
    }
}

/// All that a check needs, so that it doesn't keep the index.
pub struct Job {
    pub clang: Option<CheckCmd>,
    /// If the project is built with GCC, that one says what is wrong.
    pub gcc: Option<CheckCmd>,
    pub modules: Option<ModulePlan>,
    /// What the file uses that has edits which may not be on disk.
    pub edited: Vec<OpenFile>,
}

impl Job {
    /// `None` if it was stopped before the end.
    fn run(mut self, text: &Arc<str>, stop: &Stop) -> Option<(Vec<Json>, Option<Latest>)> {
        // GCC can't be told to read something else than what is on disk.
        if self.clang.is_some() && !self.edited.iter().all(OpenFile::is_saved) {
            self.gcc = None;
        }
        let overlay = live::overlay(&self.edited);
        if let Some(cmd) = &mut self.clang {
            if let Some(o) = &overlay {
                cmd.add_copies(o);
            }
            if let Some(m) = self.modules.filter(|_| overlay.is_some() || self.edited.is_empty()) {
                cmd.add_modules(&m.build(overlay.as_ref(), stop));
            }
        }
        let (by_clang, by_gcc) = std::thread::scope(|s| {
            let gcc = self.gcc.as_ref().map(|cmd| s.spawn(|| live::messages(cmd, text, stop, true)));
            (self.clang.as_ref().map(|cmd| live::check(cmd, text, stop)), gcc.map(|t| t.join().unwrap()))
        });

        let mut diags = Vec::new();
        let mut latest = None;
        let mut said = None;
        if let (Some(cmd), Some(r)) = (&self.clang, by_clang) {
            match r {
                Ok(None) => return None,
                Ok(Some(c)) => {
                    let macros = macro_info(text, &c.macros);
                    said = Some((cmd.compiler.clone(), c.ok, c.messages));
                    for r in &macros.inactive_ranges {
                        diags.push(json!({
                            "range": {
                                "start": {"line": r.start_line, "character": 0},
                                "end": {"line": r.end_line, "character": 1000}
                            },
                            "severity": 4,
                            "tags": [1],
                            "source": "kaon-pp",
                            "message": format!("Inactive preprocessor branch ({})", r.reason)
                        }));
                    }
                    latest = Some(Latest { text: text.clone(), symbols: c.symbols, macros });
                }
                Err(e) => said = Some((cmd.compiler.clone(), false, format!("error: can't run it: {e}"))),
            }
        }
        if let (Some(cmd), Some(r)) = (&self.gcc, by_gcc) {
            said = Some(match r {
                Ok(None) => return None,
                Ok(Some((ok, messages))) => (cmd.compiler.clone(), ok, messages),
                Err(e) => (cmd.compiler.clone(), false, format!("error: can't run it: {e}")),
            });
        }
        if let Some((compiler, ok, messages)) = said {
            diags.splice(0..0, diagnostics(&compiler, ok, &messages));
        }
        (!stop.check.load(Ordering::Relaxed)).then_some((diags, latest))
    }
}

/// What a compiler said about a file. An error in a header is shown where the file includes it.
fn diagnostics(compiler: &str, ok: bool, messages: &str) -> Vec<Json> {
    let mut diags = parse_compiler_diagnostics(messages);
    if ok || diags.iter().any(|d| d["severity"].as_u64() == Some(1)) {
        return diags;
    }
    let mut line = 0;
    let mut error = messages.lines().find(|l| !l.trim().is_empty()).unwrap_or("no message").to_string();
    for l in messages.lines() {
        if let Some(n) = l.strip_prefix("In file included from <stdin>:") {
            line = n
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(1)
                .saturating_sub(1);
        }
        if l.contains("error") {
            error = l.trim().to_string();
            break;
        }
    }
    diags.push(json!({
        "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 1000}},
        "severity": 1,
        "source": "kaon-cpp",
        "message": format!("{compiler} failed: {error}")
    }));
    diags
}

enum Ask {
    Client(Client),
    Changed(Doc),
    Closed(String),
    /// A request for the diagnostics of a file, with the name of the last ones that the client has.
    Pull(Json, Option<String>, Doc),
    Cancel(Json),
    /// Other files changed, which open ones may depend on.
    Others,
    Tidy(Doc),
    /// The index of a workspace is there now.
    Indexed,
}

/// What is being checked.
struct Runs {
    /// Nothing for clang-tidy.
    uri: Option<String>,
    /// Open files that it uses, as they were when it started.
    uses: Vec<(String, u64)>,
    stop: Arc<Stop>,
}

type Running = Arc<Mutex<Option<Runs>>>;

pub struct Worker {
    asks: Sender<Ask>,
    running: Running,
}

impl Worker {
    pub fn start(hub: &Arc<RwLock<SharedHub>>, out: &Out) -> Worker {
        let (asks, incoming) = channel();
        let running = Running::default();
        let state = State {
            hub: hub.clone(),
            out: out.clone(),
            running: running.clone(),
            client: Client::default(),
            docs: HashMap::new(),
            open: Open::new(),
            edited: HashSet::new(),
            seen: HashMap::new(),
            others: false,
            changed: Vec::new(),
            pulls: Vec::new(),
            tidy: None,
            requests: 0,
        };
        std::thread::spawn(move || state.work(&incoming));
        Worker { asks, running }
    }

    fn ask(&self, a: Ask) {
        let _ = self.asks.send(a);
    }

    /// Stops what runs, if it's for this file, or uses it with another text, or isn't urgent.
    fn stop(&self, uri: &str, now: Option<u64>) {
        if let Some(r) = &*self.running.lock().unwrap() {
            let path = path_key(&uri_to_path(uri));
            let is_outdated = r.uses.iter().any(|(p, hash)| *p == path && Some(*hash) != now);
            if is_outdated || r.uri.as_deref().is_none_or(|u| u == uri) {
                r.stop.check.store(true, Ordering::Relaxed);
            }
            if is_outdated {
                r.stop.headers.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn client(&self, c: Client) {
        self.ask(Ask::Client(c));
    }

    pub fn changed(&self, d: Doc) {
        let uri = d.uri.clone();
        let hash = OpenFile::new(&uri, &d.text).hash;
        self.ask(Ask::Changed(d));
        self.stop(&uri, Some(hash));
    }

    pub fn closed(&self, uri: &str) {
        self.ask(Ask::Closed(uri.to_string()));
        self.stop(uri, file_hash(&uri_to_path(uri)));
    }

    pub fn pull(&self, id: &Json, previous: Option<&str>, d: Doc) {
        self.ask(Ask::Pull(id.clone(), previous.map(String::from), d));
    }

    pub fn cancel(&self, id: &Json) {
        self.ask(Ask::Cancel(id.clone()));
    }

    pub fn others_changed(&self) {
        self.ask(Ask::Others);
    }

    pub fn tidy(&self, d: Doc) {
        self.ask(Ask::Tidy(d));
    }

    /// Reads a workspace without making anybody wait. Until it's there, only what is open is known of it.
    pub fn index(&self, hub: &Arc<RwLock<SharedHub>>, root: &str) {
        let Some(root) = hub.write().unwrap().begin_index(root) else { return };
        let (hub, asks) = (hub.clone(), self.asks.clone());
        std::thread::spawn(move || {
            let mut ws = crate::cpp_index::CppWorkspaceIndex::new(&root);
            let stats = ws.index_workspace_resumable(false);
            let packed = (!stats.is_saved && stats.total_files > 0).then(|| ws.pack());
            hub.write().unwrap().end_index(root, ws);
            let _ = asks.send(Ask::Indexed);
            // This takes long, and nobody waits for it.
            if let Some(p) = packed {
                let _ = crate::cpp_index::save_packed(&stats.index_path, &p);
            }
        });
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(r) = &*self.running.lock().unwrap() {
            r.stop.check.store(true, Ordering::Relaxed);
        }
    }
}

struct State {
    hub: Arc<RwLock<SharedHub>>,
    out: Out,
    running: Running,
    client: Client,
    docs: HashMap<String, Doc>,
    /// The C++ files that are open, and which of them had another text than on disk since then. Others get those from here,
    /// also when they are saved, so that nothing is compiled again then.
    open: Open,
    edited: HashSet<String>,
    /// What the last results of each file were for.
    seen: HashMap<String, (String, u64)>,
    /// Whether files changed that open ones may depend on.
    others: bool,
    /// What has to be checked. The last one was edited last, and comes first.
    changed: Vec<String>,
    /// Requests that wait: their ids, the last results that the client has, and the files.
    pulls: Vec<(Json, Option<String>, String)>,
    tidy: Option<Doc>,
    requests: usize,
}

impl State {
    fn next_ready_uri(&self) -> Option<String> {
        let hub = self.hub.read().unwrap();
        let ready = |u: &&String| self.docs.get(*u).is_none_or(|d| !hub.is_indexing(d));
        self.changed
            .iter()
            .rev()
            .find(ready)
            .or_else(|| self.pulls.iter().rev().map(|(_, _, u)| u).find(ready))
            .cloned()
    }

    fn is_tidy_ready(&self) -> bool {
        self.tidy.as_ref().is_some_and(|d| !self.hub.read().unwrap().is_indexing(d))
    }

    fn work(mut self, incoming: &Receiver<Ask>) {
        loop {
            if self.next_ready_uri().is_none() && !self.others && !self.is_tidy_ready() {
                match incoming.recv() {
                    Ok(a) => self.take(a),
                    Err(_) => return,
                }
            }
            loop {
                match incoming.recv_timeout(PAUSE) {
                    Ok(a) => self.take(a),
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            if let Some(uri) = self.next_ready_uri() {
                self.check(&uri);
            } else if std::mem::take(&mut self.others) {
                self.check_others();
            } else if self.is_tidy_ready()
                && let Some(d) = self.tidy.take()
            {
                self.run_tidy(d);
            }
        }
    }

    fn take(&mut self, a: Ask) {
        match a {
            Ask::Client(c) => self.client = c,
            Ask::Changed(d) => {
                self.changed.retain(|u| *u != d.uri);
                self.changed.push(d.uri.clone());
                let f = OpenFile::new(&uri_to_path(&d.uri), &d.text);
                let before = self.open.get(&path_key(&f.path)).map(|f| f.hash).or_else(|| file_hash(&f.path));
                self.others |= before != Some(f.hash) && self.has_dependents(&d);
                self.open.insert(path_key(&f.path), f);
                self.docs.insert(d.uri.clone(), d);
            }
            Ask::Closed(uri) => {
                let path = path_key(&uri_to_path(&uri));
                self.others |= self.open.remove(&path).is_some_and(|f| !f.is_saved());
                self.edited.remove(&path);
                self.seen.remove(&uri);
                self.docs.remove(&uri);
                self.changed.retain(|u| *u != uri);
                let (closed, rest) = std::mem::take(&mut self.pulls).into_iter().partition(|(_, _, u)| *u == uri);
                self.pulls = rest;
                for (id, _, _) in closed {
                    self.reply(&id, "result", json!({"kind": "full", "items": []}));
                }
            }
            Ask::Pull(id, previous, d) => {
                self.pulls.push((id, previous, d.uri.clone()));
                self.docs.insert(d.uri.clone(), d);
            }
            Ask::Cancel(id) => {
                if let Some(i) = self.pulls.iter().position(|(p, _, _)| *p == id) {
                    self.pulls.remove(i);
                    self.reply(&id, "error", json!({"code": -32800, "message": "Request cancelled"}));
                }
            }
            Ask::Others => self.others = true,
            Ask::Tidy(d) => self.tidy = Some(d),
            Ask::Indexed => {
                if self.client.refreshes_tokens {
                    self.request("workspace/semanticTokens/refresh");
                }
            }
        }
    }

    fn has_dependents(&self, d: &Doc) -> bool {
        let hub = self.hub.read().unwrap();
        let path = uri_to_path(&d.uri);
        hub.workspaces.get(&hub.workspace_key_for(&path, &d.roots)).is_some_and(|ws| ws.has_dependents(&path))
    }

    /// Checks the open files again for which something else changed.
    fn check_others(&mut self) {
        let hub = self.hub.read().unwrap();
        let is_outdated = |d: &&Doc| {
            self.open.contains_key(&path_key(&uri_to_path(&d.uri)))
                && !self.changed.contains(&d.uri)
                && self.seen.get(&d.uri).is_none_or(|k| hub.key(d, &self.open) != *k)
        };
        let uris: Vec<String> = self.docs.values().filter(is_outdated).map(|d| d.uri.clone()).collect();
        drop(hub);
        if uris.is_empty() {
            return;
        }
        self.changed.splice(0..0, uris);
        if self.client.pulls && self.client.refreshes_diagnostics {
            self.request("workspace/diagnostic/refresh");
        }
    }

    fn reply(&self, id: &Json, what: &str, value: Json) {
        let mut m = json!({"jsonrpc": "2.0", "id": id.clone()});
        m[what] = value;
        send(&self.out, &m);
    }

    fn request(&mut self, method: &str) {
        self.requests += 1;
        send(&self.out, &json!({"jsonrpc": "2.0", "id": format!("kaon-{}", self.requests), "method": method}));
    }

    /// Runs something that an edit can stop.
    fn stoppable<T>(&self, uri: Option<String>, uses: Vec<(String, u64)>, f: impl FnOnce(&Stop) -> T) -> T {
        let stop = Arc::new(Stop::default());
        *self.running.lock().unwrap() = Some(Runs { uri, uses, stop: stop.clone() });
        let r = f(&stop);
        *self.running.lock().unwrap() = None;
        r
    }

    fn check(&mut self, uri: &str) {
        let Some(doc) = self.docs.get(uri).cloned() else {
            self.changed.retain(|u| u != uri);
            self.pulls.retain(|(_, _, u)| u != uri);
            return;
        };
        let prepared = live::timed("preparing", || {
            let hub = self.hub.read().unwrap();
            if hub.is_indexing(&doc) {
                // Without the index, it isn't known how the file is compiled.
                return None;
            }
            let (key, used) = hub.key_and_uses(&doc, &self.open);
            if let Some(known) = hub.diag_cache.get(&key) {
                return Some((key, Ok(known.clone())));
            }
            let used: Vec<OpenFile> = used.iter().filter_map(|k| self.open.get(k).cloned()).collect();
            self.edited.extend(used.iter().filter(|f| !f.is_saved()).map(|f| path_key(&f.path)));
            let edited = used.iter().filter(|f| self.edited.contains(&path_key(&f.path))).cloned().collect();
            let uses = used.iter().map(|f| (path_key(&f.path), f.hash)).collect();
            Some((key, Err((hub.job(&doc, &self.open, edited), uses))))
        });
        let Some((key, known)) = prepared else { return };
        self.changed.retain(|u| u != uri);
        let (id, diags) = match known {
            Ok(k) => k,
            Err((job, uses)) => {
                let Some((diags, latest)) = self.stoppable(Some(uri.to_string()), uses, |s| job.run(&doc.text, s)) else {
                    // The edit that stopped it is on its way here, and may be of another file.
                    self.changed.insert(0, uri.to_string());
                    return;
                };
                self.hub.write().unwrap().finish(key.clone(), diags, latest)
            }
        };
        self.seen.insert(uri.to_string(), key);

        let in_columns = |mut items: Json| {
            if self.client.encoding != PositionEncoding::Utf8 {
                let open = HashMap::from([(doc.uri.clone(), doc.text.to_string())]);
                Columns::new(self.client.encoding, &open).convert(&mut items, &uri_to_path(uri));
            }
            items
        };
        let items = in_columns(Json::Array(diags));
        let (asked, rest) = std::mem::take(&mut self.pulls).into_iter().partition(|(_, _, u)| u == uri);
        self.pulls = rest;
        for (request, previous, _) in asked {
            let result = if previous.as_ref() == Some(&id) {
                json!({"kind": "unchanged", "resultId": id.clone()})
            } else {
                json!({"kind": "full", "resultId": id.clone(), "items": items.clone()})
            };
            self.reply(&request, "result", result);
        }
        if !self.client.pulls {
            let params = json!({"uri": uri, "diagnostics": items});
            send(&self.out, &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params}));
        }
        // Types are known now.
        if self.client.refreshes_hints {
            self.request("workspace/inlayHint/refresh");
        }
    }

    fn run_tidy(&mut self, doc: Doc) {
        let path = uri_to_path(&doc.uri);
        let job: Option<TidyJob> = {
            let hub = self.hub.read().unwrap();
            if hub.is_indexing(&doc) || hub.tidy_report(&path, &doc.text).is_some() {
                return;
            }
            hub.workspaces.get(&hub.workspace_key_for(&path, &doc.roots)).and_then(|ws| tidy_job(ws, &path, None))
        };
        // Without one there is nothing to say, which needn't be tried again.
        let report = match job {
            Some(j) => match self.stoppable(None, Vec::new(), |s| (j.run(&s.check), s.check.load(Ordering::Relaxed))) {
                (_, true) => return,
                (r, false) => r.unwrap_or_default(),
            },
            None => Default::default(),
        };
        self.hub.write().unwrap().tidy.insert(path, (doc.text, report));
    }
}
