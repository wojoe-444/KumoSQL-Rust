//! Local LSP adapter. Only open buffers participate in the project.
use kumosql::{
    editor::{Budget, Cancellation, Editor},
    pipeline::ProjectSession,
    Kumo,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    sync::{mpsc, Arc, Mutex},
};

fn frame(input: &mut impl BufRead) -> io::Result<Option<Value>> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut header = String::new();
    let mut length = None;
    loop {
        let mut line = String::new();
        if input.by_ref().take(8192).read_line(&mut line)? == 0 && header.is_empty() {
            return Ok(None);
        }
        if !line.ends_with("\r\n") || header.len() + line.len() > 8192 {
            return Err(invalid());
        }
        if line == "\r\n" {
            break;
        }
        header.push_str(&line);
        let (name, value) = line.split_once(':').ok_or_else(invalid)?;
        if name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(invalid());
            }
            length = value.trim().parse::<usize>().ok();
            if length.is_none() {
                return Err(invalid());
            }
        }
    }
    let mut bytes = vec![
        0;
        length
            .filter(|n| *n <= 8 * 1024 * 1024)
            .ok_or_else(invalid)?
    ];
    input.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid())
}

fn send(out: &mut impl Write, message: Value) -> io::Result<()> {
    let body = message.to_string();
    write!(out, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    out.flush()
}

fn position(text: &str, byte: usize) -> Value {
    let prefix = &text[..byte];
    let line = prefix.bytes().filter(|&b| b == b'\n').count();
    let tail = prefix
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r');
    json!({"line":line,"character":tail.encode_utf16().count()})
}

fn range(text: &str, start: usize, end: usize) -> Value {
    json!({"start":position(text,start),"end":position(text,end)})
}

fn offset(text: &str, p: &Value) -> Option<usize> {
    let index = usize::try_from(p["line"].as_u64()?).ok()?;
    let mut units = usize::try_from(p["character"].as_u64()?).ok()?;
    let mut lines = text.split('\n');
    let mut byte = 0;
    for _ in 0..index {
        byte += lines.next()?.len() + 1;
    }
    for c in lines.next()?.trim_end_matches('\r').chars() {
        if units == 0 {
            break;
        }
        units = units.checked_sub(c.len_utf16())?;
        byte += c.len_utf8();
    }
    (units == 0).then_some(byte)
}

fn apply(text: &mut String, changes: &Value) -> Option<()> {
    for change in changes.as_array()? {
        let replacement = change["text"].as_str()?;
        if let Some(r) = change.get("range") {
            let a = offset(text, &r["start"])?;
            let b = offset(text, &r["end"])?;
            if a > b {
                return None;
            }
            text.replace_range(a..b, replacement);
        } else {
            *text = replacement.to_string();
        }
        if text.len() > Budget::default().max_bytes {
            return None;
        }
    }
    Some(())
}

struct Buffer {
    name: String,
    version: i64,
}

struct Server {
    editor: Editor,
    project: ProjectSession,
    open: HashMap<String, Buffer>,
    ready: bool,
    shutdown: bool,
}

fn diagnostics(uri: &str, version: Option<i64>, items: Value) -> Value {
    let mut params = json!({"uri":uri,"diagnostics":items});
    if let Some(v) = version {
        params["version"] = json!(v);
    }
    json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":params})
}

impl Server {
    fn new() -> Self {
        Self {
            editor: Editor::new(Kumo::new(), 0),
            project: Kumo::project(),
            open: HashMap::new(),
            ready: false,
            shutdown: false,
        }
    }
    fn close(&mut self, uri: &str) {
        if let Some(doc) = self.open.remove(uri) {
            let _ = self.project.remove(&doc.name);
        }
    }
    fn notify(&mut self, method: &str, p: &Value) -> Option<Value> {
        if !self.ready || self.shutdown {
            return None;
        }
        let doc = &p["textDocument"];
        let uri = doc["uri"].as_str()?;
        if method == "textDocument/didClose" {
            self.close(uri);
            return Some(diagnostics(uri, None, json!([])));
        }
        let version = doc["version"].as_i64()?;
        if self.open.get(uri).is_some_and(|b| b.version >= version) {
            return None;
        }
        let (name, text) = match method {
            "textDocument/didOpen" => {
                let base = uri.rsplit('/').next()?;
                let name = base.strip_suffix(".sql").unwrap_or(base);
                if self
                    .open
                    .iter()
                    .any(|(key, b)| key != uri && b.name == name)
                {
                    return Some(diagnostics(uri, Some(version), problem("duplicate_name")));
                }
                (name.to_owned(), doc["text"].as_str()?.to_string())
            }
            "textDocument/didChange" => {
                let b = self.open.get(uri)?;
                let mut text = self.project.document_text(&b.name)?.to_owned();
                if apply(&mut text, &p["contentChanges"]).is_none() {
                    self.close(uri);
                    return Some(diagnostics(uri, Some(version), problem("resync_required")));
                }
                (b.name.clone(), text)
            }
            _ => return None,
        };
        let budget = Budget::default();
        if text.len() > budget.max_bytes || self.project.upsert(&name, &text).is_err() {
            self.close(uri);
            return Some(diagnostics(uri, Some(version), problem("buffer_limit")));
        }
        self.open.insert(uri.into(), Buffer { name, version });
        let items=match self.editor.inspect(&text,&budget) {
            Ok(report)=>Value::Array(report.diagnostics.iter().map(|d|{
                let r=d.span.map_or_else(||range("",0,0),|s|range(&text,s.start,s.end));
                let (severity,message)=match d.code {
                    "incomplete_lineage"=>(2,"Some dependencies could not be resolved"),
                    "lex_error"=>(1,"Invalid or unfinished token"),
                    "parse_error"=>(1,"Invalid or incomplete SQL"),
                    _=>(2,"Analysis unavailable for this input"),
                };
                json!({"range":r,"severity":severity,"source":"kumosql","code":d.code,"message":message})
            }).collect()),
            Err(_)=>problem("analysis_limit")
        };
        Some(diagnostics(uri, Some(version), items))
    }

    fn request(&mut self, method: &str, p: &Value, token: &Cancellation) -> Result<Value, i32> {
        if self.shutdown {
            return Err(-32600);
        }
        if method == "initialize" {
            if self.ready {
                return Err(-32600);
            }
            self.ready = true;
            return Ok(
                json!({"capabilities":{"textDocumentSync":2,"positionEncoding":"utf-16",
            "documentFormattingProvider":true,"codeActionProvider":true,"definitionProvider":true}}),
            );
        }
        if !self.ready {
            return Err(-32002);
        }
        if method == "shutdown" {
            self.shutdown = true;
            return Ok(Value::Null);
        }
        if !matches!(
            method,
            "textDocument/formatting" | "textDocument/codeAction" | "textDocument/definition"
        ) {
            return Err(-32601);
        }
        let uri = p["textDocument"]["uri"].as_str().ok_or(-32602)?;
        let b = self.open.get(uri).ok_or(-32602)?;
        let text = self.project.document_text(&b.name).ok_or(-32602)?;
        match method {
            "textDocument/formatting" => {
                let Ok(q) = Kumo::new().query(text) else {
                    return Ok(Value::Null);
                };
                let Ok(f) = q.format() else {
                    return Ok(Value::Null);
                };
                Ok(json!([{"range":range(text,0,text.len()),"newText":f.sql}]))
            }
            "textDocument/codeAction" => {
                let budget = Budget {
                    cancellation: token.clone(),
                    ..Budget::default()
                };
                let report = self.editor.inspect(text, &budget).map_err(|_| -32803)?;
                let mut actions = vec![];
                for edit in report
                    .diagnostics
                    .iter()
                    .filter_map(|d| d.suggestion.as_ref())
                {
                    let change = json!({"range":range(text,edit.range.start,edit.range.end),"newText":edit.replacement});
                    actions.push(json!({"title":"Insert missing closing parenthesis","kind":"quickfix",
                    "edit":{"documentChanges":[{"textDocument":{"uri":uri,"version":b.version},"edits":[change]}]}}));
                }
                Ok(Value::Array(actions))
            }
            _ => {
                let byte = offset(text, &p["position"]).ok_or(-32602)?;
                let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '-');
                let left = text[..byte].trim_end_matches(word).len();
                let right = text.len() - text[byte..].trim_start_matches(word).len();
                let name = &text[left..right];
                if name.is_empty()
                    || !Kumo::new()
                        .query(text)
                        .is_ok_and(|q| q.tables().iter().any(|t| t.eq_ignore_ascii_case(name)))
                {
                    return Ok(Value::Null);
                }
                let name = name.to_owned();
                let snapshot = self.project.snapshot();
                let Some(id) = snapshot
                    .resolve(&name)
                    .and_then(|key| snapshot.document_of(&key))
                else {
                    return Ok(Value::Null);
                };
                let target = self
                    .open
                    .iter()
                    .find(|(_, b)| self.project.document_id(&b.name) == Some(id));
                Ok(target.map_or(
                    Value::Null,
                    |(uri, _)| json!({"uri":uri,"range":range("",0,0)}),
                ))
            }
        }
    }
}

fn problem(code: &str) -> Value {
    json!([{"range":range("",0,0),"code":code,"severity":1,"source":"kumosql",
    "message":"Cannot analyze this buffer. Check its size and name, then reopen it."}])
}

/// Process a framed stream. The result is true after an orderly shutdown and exit.
/// Read cancellation on the caller thread while the worker processes ordered edits.
pub fn serve(mut input: impl BufRead, mut out: impl Write + Send + 'static) -> io::Result<bool> {
    let pending = Arc::new(Mutex::new(HashMap::<Value, Cancellation>::new()));
    let active = pending.clone();
    let (tx, rx) = mpsc::sync_channel::<(Value, Cancellation)>(8);
    let worker = std::thread::spawn(move || {
        let mut server = Server::new();
        for (message, token) in rx {
            let method = message["method"].as_str().unwrap_or_default();
            let params = &message["params"];
            if method == "exit" {
                return Ok(server.shutdown);
            }
            if let Some(id) = message.get("id") {
                let mut result = if token.is_cancelled() {
                    Err(-32800)
                } else {
                    server.request(method, params, &token)
                };
                active.lock().unwrap().remove(id);
                if token.is_cancelled() {
                    result = Err(-32800);
                }
                let response = match result {
                    Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
                    Err(code) => {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":if code==-32800 {"Request cancelled"}else{"Invalid or unavailable request"}}})
                    }
                };
                send(&mut out, response)?;
            } else if let Some(event) = server.notify(method, params) {
                send(&mut out, event)?;
            }
        }
        Ok(false)
    });
    while let Some(message) = frame(&mut input)? {
        if message["method"] == "$/cancelRequest" {
            if let Some(token) = pending.lock().unwrap().get(&message["params"]["id"]) {
                token.cancel();
            }
            continue;
        }
        let token = Cancellation::default();
        if let Some(id) = message.get("id") {
            pending.lock().unwrap().insert(id.clone(), token.clone());
        }
        let done = message["method"] == "exit";
        if tx.send((message, token)).is_err() || done {
            break;
        }
    }
    drop(tx);
    worker
        .join()
        .map_err(|_| io::Error::other("language server stopped"))?
}
