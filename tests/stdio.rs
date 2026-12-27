use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const DOC: &str = "file:///paper.md";
const PDF: &str = "zotero://open-pdf/library/items/PDF00001?page=3&annotation=ANNOT001";
const SELECT: &str = "zotero://select/library/items/PAPER001";
const GROUP_SELECT: &str = "zotero://select/groups/42/items/PAPER001";
const GROUP_PDF: &str = "zotero://open-pdf/groups/42/items/PDF00001?page=9&annotation=ANNOT001";

#[derive(Clone, Copy)]
enum Fault {
    EmptyPage,
    DuplicatePage,
    VersionDrift,
    StalledBody,
}

struct Library {
    version: u64,
    items: Vec<Value>,
    unavailable: bool,
    failures: u32,
    not_modified: u32,
    server_id: &'static str,
    fault: Option<Fault>,
    stalled: u32,
    disconnected: u32,
    key_pages: u32,
    groups: BTreeMap<u64, Library>,
    discoveries: u32,
    deltas: Vec<u64>,
    item_pages: u32,
}

impl Library {
    fn new(version: u64, items: Vec<Value>) -> Self {
        Self {
            version,
            items,
            unavailable: false,
            failures: 0,
            not_modified: 0,
            server_id: "fixture",
            fault: None,
            stalled: 0,
            disconnected: 0,
            key_pages: 0,
            groups: BTreeMap::new(),
            discoveries: 0,
            deltas: Vec::new(),
            item_pages: 0,
        }
    }
}

struct Zotero {
    endpoint: String,
    state: Arc<Mutex<Library>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Zotero {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut items = (0..100)
            .map(|i| json!({"key": format!("HTML{i:04}"), "itemType": "attachment", "contentType": "text/html", "version": 0}))
            .collect::<Vec<_>>();
        items.extend([
            json!({"key":"PAPER001", "itemType":"journalArticle", "citationKey":"li2025", "title":"量子材料", "date":"2025", "creators":[{"lastName":"李明"}],
                "publicationTitle":"材料学报", "tags":[{"tag":"超导"}, {"tag":"实验"}],
                "extra":"Citation Key: shadow\r\nDOI: 10.1/hidden\narXiv: 2510.001\nOriginal Date: 1998\nTeX.ids: legacy\n阅读阶段：精读\r\n 评分 : 4/5 \n短评: 方法: 可复现\n没有分隔符\n: skip\n空值:   ", "version":1}),
            json!({"key":"NOTE0001","parentItem":"PAPER001","itemType":"note","note":"<p>private note body</p>","version":1}),
            json!({"key":"NOTE0002","parentItem":"PAPER001","itemType":"note","deleted":true,"version":1}),
            json!({"key":"NOTE0003","itemType":"note","version":1}),
            json!({"key":"PAPER002", "itemType":"book", "extra":"Citation Key: oldBook", "title":"Old book", "version":1}),
            json!({"key":"PAPER003", "itemType":"book", "citationKey":"test-case_2026:proof", "title":"Punctuated citekey", "version":1}),
            json!({"key":"PDF00001", "itemType":"attachment", "parentItem":"PAPER001", "contentType":"application/pdf", "version":1}),
            json!({"key":"ANNOT001", "itemType":"annotation", "parentItem":"PDF00001", "annotationType":"highlight", "annotationText":"关键结论", "annotationComment":"Context", "annotationPageLabel":"iv", "annotationPosition":"{\"pageIndex\":2}", "version":1}),
        ]);
        let state = Arc::new(Mutex::new(Library::new(1, items)));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let state = state.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    reply(stream.unwrap(), &state);
                }
            })
        };
        Self {
            endpoint: format!("http://{addr}"),
            state,
            stop,
            thread: Some(worker),
        }
    }
}

impl Drop for Zotero {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.endpoint.strip_prefix("http://").unwrap());
        self.thread.take().unwrap().join().unwrap();
    }
}

fn reply(mut stream: TcpStream, state: &Mutex<Library>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    // Shutdown can cancel a background GET after TCP connect but before any bytes.
    let mut request = String::new();
    if reader.read_line(&mut request).unwrap() == 0 {
        return;
    }
    let mut conditional = None;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("If-Modified-Since-Version")
        {
            conditional = value.trim().parse::<u64>().ok();
        }
    }
    let url = reqwest::Url::parse(&format!(
        "http://local{}",
        request.split_whitespace().nth(1).unwrap()
    ))
    .unwrap();
    assert_eq!(request.split_whitespace().next(), Some("GET"));
    let query = url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    let number = |key: &str| query.get(key).and_then(|n| n.parse::<usize>().ok());
    let mut root = state.lock().unwrap();
    let start = number("start").unwrap_or_default();
    if url.path() == "/api/users/0/groups" {
        root.discoveries += 1;
        // Zotero 11 omits Last-Modified-Version on this route. Force pagination.
        let page: Vec<_> = root
            .groups
            .keys()
            .skip(start)
            .take(1)
            .map(|id| json!({"id":id}))
            .collect();
        let body = Value::Array(page).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nZotero-Server-ID: {}\r\nTotal-Results: {}\r\n\r\n{body}", body.len(), root.server_id, root.groups.len()).unwrap();
        return;
    }
    let scope = url
        .path()
        .strip_prefix("/api/groups/")
        .and_then(|s| s.strip_suffix("/items"))
        .map(|id| id.parse::<u64>().unwrap());
    let library = match scope {
        None => {
            assert_eq!(url.path(), "/api/users/0/items");
            &mut *root
        }
        Some(id) => root
            .groups
            .get_mut(&id)
            .expect("request for an unselected group"),
    };
    if let Some(version) = conditional {
        assert_eq!(number("since"), Some(version as usize));
        library.deltas.push(version);
    }
    let server_id = library.server_id;
    if let Some(Fault::StalledBody) = library.fault {
        library.fault = None;
        write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 500\r\nLast-Modified-Version: {}\r\nZotero-Server-ID: {server_id}\r\nTotal-Results: 1\r\n\r\n[", library.version).unwrap();
        library.stalled += 1;
        drop(root);
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut byte = [0];
        if matches!(stream.read(&mut byte), Ok(0)) {
            state.lock().unwrap().disconnected += 1;
        }
        return;
    }
    if library.unavailable {
        library.failures += 1;
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        return;
    }
    if conditional.is_some_and(|version| library.version <= version) {
        library.not_modified += 1;
        write!(stream, "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nLast-Modified-Version: {}\r\nZotero-Server-ID: {server_id}\r\n\r\n", library.version).unwrap();
        return;
    }
    let keys = query.get("format").is_some_and(|v| v == "keys");
    if keys && start > 0 {
        library.key_pages += 1;
    } else if !keys && start > 0 {
        library.item_pages += 1;
    }
    let results = library
        .items
        .iter()
        .filter(|i| match query.get("itemType").map(|v| v.as_ref()) {
            Some("annotation") => i["itemType"] == "annotation",
            Some("-annotation") => i["itemType"] != "annotation",
            other => panic!("unexpected item type filter: {other:?}"),
        })
        .filter(|i| number("since").is_none_or(|v| i["version"].as_u64().unwrap() > v as u64))
        .collect::<Vec<_>>();
    let total = results.len();
    let mut version = library.version;
    let body = if keys {
        results
            .iter()
            .skip(start)
            .take(50)
            .map(|i| i["key"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        let (start, limit) = match (start, library.fault) {
            (1.., Some(Fault::EmptyPage)) => (start, 0),
            (1.., Some(Fault::DuplicatePage)) => (0, total - start),
            (1.., Some(Fault::VersionDrift)) => {
                version += 1;
                (start, total)
            }
            _ => (start, number("limit").unwrap_or(total)),
        };
        Value::Array(
            results
                .into_iter()
                .skip(start)
                .take(limit)
                .map(|i| {
                    let mut data = i.clone();
                    let library = data
                        .as_object_mut()
                        .unwrap()
                        .remove("library")
                        .unwrap_or_else(|| match scope {
                            Some(id) => json!({"type":"group","id":id}),
                            None => json!({"type":"user","id":123}),
                        });
                    json!({"library":library, "data":data})
                })
                .collect(),
        )
        .to_string()
    };
    write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nLast-Modified-Version: {version}\r\nZotero-Server-ID: {server_id}\r\nTotal-Results: {total}\r\n\r\n{body}", body.len()).unwrap();
}

struct Lsp {
    child: Child,
    input: ChildStdin,
    output: mpsc::Receiver<Value>,
    id: u64,
}

impl Lsp {
    fn start(endpoint: &str, cache: &Path) -> Self {
        Self::start_polling(endpoint, cache, "0")
    }

    fn start_polling(endpoint: &str, cache: &Path, seconds: &str) -> Self {
        Self::configured(endpoint, cache, seconds, Value::Null)
    }

    fn configured(endpoint: &str, cache: &Path, seconds: &str, options: Value) -> Self {
        Self::with_flags(endpoint, cache, seconds, options, &[])
    }

    fn with_flags(
        endpoint: &str,
        cache: &Path,
        seconds: &str,
        options: Value,
        flags: &[&str],
    ) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zotero-lsp"))
            .args([
                "--endpoint",
                endpoint,
                "--refresh-seconds",
                seconds,
                "--cache",
            ])
            .arg(cache)
            .args(flags)
            // No test command may launch the user's real Zotero URI handler.
            .env("PATH", cache.parent().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            loop {
                let mut size = None;
                loop {
                    let mut line = String::new();
                    if output.read_line(&mut line).unwrap() == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(length) = line.strip_prefix("Content-Length: ") {
                        size = Some(length.trim().parse::<usize>().unwrap());
                    } else {
                        assert!(
                            line.starts_with("Content-Type:"),
                            "unexpected stdout: {line}"
                        );
                    }
                }
                let mut frame = vec![0; size.expect("LSP frame lacks length")];
                output.read_exact(&mut frame).unwrap();
                if send.send(serde_json::from_slice(&frame).unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut lsp = Self {
            child,
            input,
            output: recv,
            id: 0,
        };
        let init = lsp.request(
            "initialize",
            json!({"initializationOptions":options, "capabilities":{
                "workspace":{"workspaceEdit":{"documentChanges":true}},
                "textDocument":{"codeAction":{"codeActionLiteralSupport":{"codeActionKind":{"valueSet":[""]}}}}
            }}),
        );
        assert_eq!(init["capabilities"]["positionEncoding"], "utf-16");
        for capability in [
            "definitionProvider",
            "referencesProvider",
            "documentSymbolProvider",
            "documentHighlightProvider",
        ] {
            assert_eq!(init["capabilities"][capability], true, "{capability}");
        }
        lsp.notify("initialized", json!({}));
        lsp
    }

    fn send(&mut self, msg: &Value) {
        let body = msg.to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.input.flush().unwrap();
    }

    fn next(&self) -> Value {
        self.output
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for LSP frame")
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc":"2.0", "method":method, "params":params}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params);
        let msg = self.response(id);
        assert!(msg.get("error").is_none(), "{method}: {msg}");
        msg["result"].clone()
    }

    fn begin(&mut self, method: &str, params: Value) -> u64 {
        self.id += 1;
        self.send(&json!({"jsonrpc":"2.0", "id":self.id, "method":method, "params":params}));
        self.id
    }

    fn response(&self, id: u64) -> Value {
        loop {
            let msg = self.next();
            if msg["id"] == id {
                return msg;
            }
        }
    }

    fn open(&mut self, text: &str) {
        self.open_as("markdown", text);
    }

    fn open_as(&mut self, language: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{"uri":DOC,"languageId":language,"version":1,"text":text}}),
        );
    }

    fn change(&mut self, version: usize, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument":{"uri":DOC,"version":version},"contentChanges":[{"text":text}]
            }),
        );
    }

    fn actions(&mut self, line: usize, character: usize) -> Value {
        let pos = json!({"line":line,"character":character});
        self.request("textDocument/codeAction", json!({
            "textDocument":{"uri":DOC},"range":{"start":pos,"end":pos},"context":{"diagnostics":[]}
        }))
    }

    fn refresh(&mut self) {
        self.request(
            "workspace/executeCommand",
            json!({"command":"zotero.refresh"}),
        );
    }

    fn diagnostics(&self, expected: usize) -> Vec<Value> {
        loop {
            let msg = self.next();
            if msg["method"] == "textDocument/publishDiagnostics" && msg["params"]["uri"] == DOC {
                let entries = msg["params"]["diagnostics"].as_array().unwrap();
                if entries.len() == expected {
                    return entries.clone();
                }
            }
        }
    }

    fn finish(mut self) {
        self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        // Keep the pipes alive until the process has handled the exit notification.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "stdio process didn't exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Lsp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cursor(line: u32, character: u32) -> Value {
    json!({"textDocument":{"uri":DOC},"position":{"line":line,"character":character}})
}

fn wait_for(mut predicate: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !predicate() {
        assert!(
            std::time::Instant::now() < deadline,
            "condition did not become true"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn citations_work_over_stdio_across_sync_and_offline_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("index.json");
    let zotero = Zotero::start();
    let endpoint = zotero.endpoint.clone();
    let mut lsp = Lsp::start(&endpoint, &cache);
    let annotation_query = "@li2025#关键";
    lsp.open(&format!("😀 [@量子]\n[@li2025; @oldBook]\n{annotation_query}\n@random / user@example.org\n`[@ignored]`\n<{PDF}>\n[@李明]\n@test-case_2026:"));

    let diagnostics = lsp.diagnostics(4);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        json!({"line":0,"character":5})
    );
    assert!(diagnostics.iter().all(|d| d["severity"] == 2));
    assert!(
        diagnostics
            .iter()
            .any(|d| d["message"].as_str().unwrap().contains("random"))
    );
    assert_eq!(
        lsp.request("textDocument/completion", cursor(6, 4))["items"][0]["textEdit"]["newText"],
        "li2025"
    );

    let completions = lsp.request("textDocument/completion", cursor(0, 7));
    let paper = &completions["items"][0];
    assert_eq!(paper["textEdit"]["newText"], "li2025");
    assert_eq!(paper["textEdit"]["range"]["start"]["character"], 5);
    assert!(
        paper["filterText"]
            .as_str()
            .unwrap()
            .contains("量子材料 李明 2025")
    );
    assert!(
        lsp.request("textDocument/completion", cursor(3, 20))
            .is_null()
    );
    assert!(
        lsp.request("textDocument/completion", cursor(4, 6))
            .is_null()
    );

    let mut colon = cursor(7, 16);
    colon["context"] = json!({"triggerKind":2,"triggerCharacter":":"});
    let completions = lsp.request("textDocument/completion", colon);
    let edit = &completions["items"][0]["textEdit"];
    assert_eq!(edit["newText"], "test-case_2026:proof");
    assert_eq!(edit["range"]["start"]["character"], 1);
    assert_eq!(edit["range"]["end"]["character"], 16);

    let end = annotation_query.encode_utf16().count() as u32;
    let completions = lsp.request("textDocument/completion", cursor(2, end));
    let edit = &completions["items"][0]["textEdit"];
    assert_eq!(
        edit["range"],
        json!({"start":{"line":2,"character":0},"end":{"line":2,"character":end}})
    );
    let annotation = edit["newText"].as_str().unwrap();
    assert!(annotation.starts_with("> 关键结论"));
    assert!(annotation.contains("Context") && annotation.contains(PDF));

    let hover = lsp.request("textDocument/hover", cursor(1, 4));
    let card = hover["contents"]["value"].as_str().unwrap();
    for visible in [
        "量子材料",
        "李明",
        "2025",
        "材料学报",
        "超导",
        "实验",
        "阅读阶段",
        "精读",
        "4/5",
        "方法: 可复现",
        "**Notes:** 1",
        "**Annotations:** 1",
        SELECT,
        "zotero://open-pdf/library/items/PDF00001",
    ] {
        assert!(card.contains(visible), "missing {visible} in {card}");
    }
    for hidden in [
        "shadow",
        "DOI",
        "arXiv",
        "1998",
        "legacy",
        "没有分隔符",
        "skip",
        "空值",
        "private note body",
    ] {
        assert!(!card.contains(hidden), "unexpected {hidden} in {card}");
    }
    assert!(
        !std::fs::read_to_string(&cache)
            .unwrap()
            .contains("private note body")
    );
    let hover = lsp.request("textDocument/hover", cursor(5, 8));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("关键结论")
    );

    let links = lsp.request(
        "textDocument/documentLink",
        json!({"textDocument":{"uri":DOC}}),
    );
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["target"] == PDF)
    );
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["target"] == SELECT && link["range"]["start"]["line"] == 1)
    );

    let actions = lsp.actions(1, 4);
    let actions = actions.as_array().unwrap();
    assert!(actions.iter().any(|a| a["kind"] == "zotero.open"
        && a["command"]["command"] == "zotero.openPdf"
        && a["command"]["arguments"][0] == "zotero://open-pdf/library/items/PDF00001"));
    assert!(
        actions
            .iter()
            .any(|a| a["command"]["command"] == "zotero.openItem")
    );
    let inserts = actions
        .iter()
        .filter_map(|a| a.get("edit"))
        .collect::<Vec<_>>();
    assert_eq!(inserts.len(), 2);
    for insert in inserts {
        let doc = &insert["documentChanges"][0];
        assert_eq!(doc["textDocument"]["version"], 1);
        assert!(doc["edits"][0]["newText"].as_str().unwrap().contains(PDF));
    }

    let linked_actions = lsp.actions(5, 8);
    assert!(
        linked_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["command"]["command"] == "zotero.openPdf"
                && action["command"]["arguments"] == json!([PDF]))
    );
    let pos = json!({"line":1,"character":4});
    for (only, count) in [
        ("zotero.open", 2),
        ("zotero.insertAnnotation", 2),
        ("quickfix", 0),
    ] {
        let result = lsp.request(
            "textDocument/codeAction",
            json!({
                "textDocument":{"uri":DOC},"range":{"start":pos,"end":pos},
                "context":{"diagnostics":[],"only":[only]}
            }),
        );
        let filtered = result.as_array().map_or(&[][..], Vec::as_slice);
        assert_eq!(filtered.len(), count);
        assert!(filtered.iter().all(|action| action["kind"] == only));
    }

    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    wait_for(|| zotero.state.lock().unwrap().not_modified == 1);

    {
        let mut state = zotero.state.lock().unwrap();
        state.version = 2;
        state.items.retain(|item| item["key"] != "PAPER002");
        state.items.retain(|item| item["key"] != "NOTE0001");
        let updated = state
            .items
            .iter_mut()
            .find(|i| i["key"] == "PAPER001")
            .unwrap();
        updated["title"] = json!("新版量子材料");
        updated["version"] = json!(2);
        let annotation = state
            .items
            .iter_mut()
            .find(|i| i["key"] == "ANNOT001")
            .unwrap();
        annotation["annotationComment"] = json!("Updated annotation");
        annotation["version"] = json!(2);
    }
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    let diagnostics = lsp.diagnostics(5);
    assert!(zotero.state.lock().unwrap().key_pages > 0);
    assert!(
        diagnostics
            .iter()
            .any(|d| d["message"].as_str().unwrap().contains("oldBook"))
    );
    let hover = lsp.request("textDocument/hover", cursor(1, 4));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("**Notes:** 0")
    );
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("新版量子材料")
    );
    let hover = lsp.request("textDocument/hover", cursor(5, 8));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Updated annotation")
    );
    // Some Zotero desktop versions do not bump the counter for purely local edits.
    {
        let mut state = zotero.state.lock().unwrap();
        let updated = state
            .items
            .iter_mut()
            .find(|i| i["key"] == "PAPER001")
            .unwrap();
        updated["title"] = json!("本地量子材料");
    }
    lsp.refresh();
    let hover = lsp.request("textDocument/hover", cursor(1, 4));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("本地量子材料")
    );
    lsp.finish();
    drop(zotero);

    let mut offline = Lsp::start(&endpoint, &cache);
    offline.open("[@li2025]\n[@oldBook]");
    let diagnostics = offline.diagnostics(1);
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("oldBook")
    );
    let hover = offline.request("textDocument/hover", cursor(0, 4));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("本地量子材料")
    );
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("精读")
    );
    offline.finish();
}

#[test]
fn automatic_refresh_backs_off_but_manual_refresh_recovers_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("index.json");
    let zotero = Zotero::start();
    zotero.state.lock().unwrap().unavailable = true;
    let mut lsp = Lsp::start_polling(&zotero.endpoint, &cache, "1");
    lsp.open("[@li2025; @unknown]");
    wait_for(|| zotero.state.lock().unwrap().failures == 1);
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    // Give the one-second automatic timer time to fire if backoff is missing.
    thread::sleep(Duration::from_millis(1250));
    {
        let mut state = zotero.state.lock().unwrap();
        assert_eq!(state.failures, 1);
        state.unavailable = false;
    }
    lsp.refresh();
    let card = lsp.request("textDocument/hover", cursor(0, 4));
    assert!(card["contents"]["value"].as_str().unwrap().contains(SELECT));
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    wait_for(|| zotero.state.lock().unwrap().not_modified > 0);
    lsp.finish();
}

#[test]
fn cold_start_without_zotero_does_not_mark_every_citation_dead() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    zotero.state.lock().unwrap().unavailable = true;
    let mut lsp = Lsp::start(&zotero.endpoint, &tmp.path().join("cache"));
    wait_for(|| zotero.state.lock().unwrap().failures == 1);
    lsp.open(&format!("[@unknown]\n{GROUP_PDF}"));
    lsp.diagnostics(0);
    assert!(
        lsp.request("textDocument/completion", cursor(0, 4))
            .is_null()
    );
    assert!(lsp.request("textDocument/hover", cursor(0, 4)).is_null());
    assert_eq!(
        lsp.actions(1, 4)[0]["command"]["arguments"],
        json!([GROUP_PDF])
    );
    lsp.finish();
}

#[test]
fn each_syntax_completes_one_key_by_metadata_and_updates_warnings() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    let mut lsp = Lsp::start(&zotero.endpoint, &tmp.path().join("cache"));
    lsp.refresh();
    for (language, prefix, suffix) in [
        ("latex", "😀 \\cite{oldBook, ", ", li2025}"),
        ("typst", "😀 #cite((<oldBook>, <", ">, <li2025>))"),
        ("markdown", "😀 [@oldBook, @", "; @li2025, p. 5]"),
    ] {
        lsp.open_as(language, &format!("{prefix}missing{suffix}"));
        let warning = &lsp.diagnostics(1)[0];
        let start = prefix.encode_utf16().count() as u32;
        assert_eq!(warning["severity"], 2);
        assert_eq!(
            warning["range"],
            json!({"start":{"line":0,"character":start}, "end":{"line":0,"character":start+7}})
        );
        for (i, query) in [
            "li20",
            "量子",
            "李明",
            "2025",
            "超导",
            "实验 2025 量子",
            "li2025",
        ]
        .iter()
        .enumerate()
        {
            lsp.change(i + 2, &format!("{prefix}{query}{suffix}"));
            let end = start + query.encode_utf16().count() as u32;
            lsp.diagnostics(usize::from(*query != "li2025"));
            let response = lsp.request("textDocument/completion", cursor(0, end));
            let edit = &response["items"][0]["textEdit"];
            assert_eq!(
                edit["newText"], "li2025",
                "{language} / {query}: {response}"
            );
            assert_eq!(
                edit["range"],
                json!({"start":{"line":0,"character":start}, "end":{"line":0,"character":end}})
            );
        }
        let hover = lsp.request("textDocument/hover", cursor(0, start + 2));
        assert_eq!(hover["contents"]["kind"], "markdown");
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("精读")
        );
        lsp.notify("textDocument/didClose", json!({"textDocument":{"uri":DOC}}));
        lsp.diagnostics(0);
    }
    lsp.finish();
}

#[test]
fn diagnostics_can_be_disabled_and_reenabled_without_editing() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    let mut lsp = Lsp::configured(
        &zotero.endpoint,
        &tmp.path().join("cache"),
        "0",
        json!({"diagnostics":false}),
    );
    lsp.refresh();
    lsp.open("[@li2025; @missing] @absent user@example.org `@ignored`");
    lsp.diagnostics(0);
    lsp.notify(
        "workspace/didChangeConfiguration",
        json!({"settings":{"zotero":{"diagnostics":true}}}),
    );
    let warnings = lsp.diagnostics(2);
    for (warning, key) in warnings.iter().zip(["missing", "absent"]) {
        assert_eq!(warning["severity"], 2);
        assert!(warning["message"].as_str().unwrap().contains(key));
    }
    lsp.notify(
        "workspace/didChangeConfiguration",
        json!({"settings":{"zotero":{"diagnostics":false}}}),
    );
    lsp.diagnostics(0);
    lsp.change(2, "[@missingAgain]");
    lsp.diagnostics(0);
    lsp.finish();
}

#[test]
fn group_links_keep_their_scope_page_and_annotation_online_and_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let zotero = Zotero::start();
    let group = json!({"type":"group","id":42, "name":"Team"});
    zotero.state.lock().unwrap().groups.insert(42, Library::new(1, vec![
        json!({"library":group,"key":"PAPER001","itemType":"conferencePaper","proceedingsTitle":"Team Proceedings","extra":"Citation Key: team2026\nRating: 5\nReview: [x](command:evil)", "title":"Team Research","version":1}),
        json!({"library":group,"key":"PDF00001","itemType":"attachment","contentType":"application/pdf","parentItem":"PAPER001","version":1}),
        json!({"library":group,"key":"ANNOT001","itemType":"annotation","parentItem":"PDF00001","annotationText":"Team quote","annotationPageLabel":"vii","annotationPosition":{"pageIndex":8},"version":1}),
    ]));
    let endpoint = zotero.endpoint.clone();
    let options = json!({"include_groups":true, "group_ids":[42]});
    let mut lsp = Lsp::configured(&endpoint, &cache, "0", options.clone());
    let page = "zotero://open-pdf/groups/42/items/PDF00001?page=17";
    let uncached = "zotero://open-pdf/groups/77/items/PDF00001?page=2";
    let personal = "zotero://open-pdf/library/items/PDF00001?page=12";
    lsp.open(&format!("[@team2026; @li2025; @dead]\n{GROUP_PDF}\n{page}\n{uncached}\n{personal}\n@team2026#Team\nzotero://open-pdf/groups/0/items/PDF00001?page=3\n{page}&cmd=evil"));
    assert!(
        lsp.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("dead")
    );
    let card = lsp.request("textDocument/hover", cursor(0, 4));
    let card = card["contents"]["value"].as_str().unwrap();
    for value in [
        "Team Research",
        "Team Proceedings",
        "**Rating:** 5",
        "**Notes:** 0",
        "**Annotations:** 1",
        GROUP_SELECT,
        "zotero://open-pdf/groups/42/items/PDF00001",
    ] {
        assert!(card.contains(value), "{value}: {card}");
    }
    assert!(!card.contains("[x](command:evil)"));
    let links = lsp.request(
        "textDocument/documentLink",
        json!({"textDocument":{"uri":DOC}}),
    );
    for target in [GROUP_SELECT, SELECT, GROUP_PDF, page, uncached, personal] {
        assert!(
            links
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["target"] == target),
            "{target}: {links}"
        );
    }
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .all(|l| l["range"]["start"]["line"].as_u64().unwrap() < 6)
    );
    for (line, uri) in [(1, GROUP_PDF), (2, page), (3, uncached), (4, personal)] {
        let actions = lsp.actions(line, 6);
        assert_eq!(actions[0]["command"]["command"], "zotero.openPdf");
        assert_eq!(actions[0]["command"]["arguments"], json!([uri]));
        let hover = lsp.request("textDocument/hover", cursor(line as u32, 6));
        if uri == uncached {
            assert!(hover.is_null());
        } else {
            assert!(hover["contents"]["value"].as_str().unwrap().contains(uri));
        }
    }
    let actions = lsp.actions(0, 4);
    assert!(
        actions
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["command"]["command"] == "zotero.openItem"
                && a["command"]["arguments"][0] == GROUP_SELECT)
    );
    assert!(lsp.actions(7, 5).is_null());
    let result = lsp.request("textDocument/completion", cursor(5, 14));
    let quote = result["items"][0]["textEdit"]["newText"].as_str().unwrap();
    assert!(
        quote.contains("Team quote") && quote.contains(GROUP_PDF) && !quote.contains("关键结论")
    );
    lsp.finish();
    assert_eq!(zotero.state.lock().unwrap().discoveries, 0);
    drop(zotero);
    let mut offline = Lsp::configured(&endpoint, &cache, "0", options);
    offline.open(&format!("@team2026 @li2025 @absent\n{GROUP_PDF}"));
    offline.diagnostics(1);
    let card = offline.request("textDocument/hover", cursor(1, 3));
    assert!(
        card["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Team quote")
    );
    assert_eq!(
        offline.actions(1, 3)[0]["command"]["arguments"],
        json!([GROUP_PDF])
    );
    offline.finish();
}

#[test]
fn incomplete_or_inconsistent_pages_never_replace_a_good_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let zotero = Zotero::start();
    let mut lsp = Lsp::start(&zotero.endpoint, &cache);
    lsp.open("[@li2025; @unknown]");
    lsp.diagnostics(1);
    let snapshot = std::fs::read(&cache).unwrap();
    for fault in [Fault::EmptyPage, Fault::DuplicatePage, Fault::VersionDrift] {
        zotero.state.lock().unwrap().fault = Some(fault);
        let id = lsp.begin(
            "workspace/executeCommand",
            json!({"command":"zotero.refresh"}),
        );
        let message = lsp.response(id);
        assert_eq!(message["error"]["code"], -32603, "{message}");
        assert_eq!(std::fs::read(&cache).unwrap(), snapshot);
        let hover = lsp.request("textDocument/hover", cursor(0, 4));
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("量子材料")
        );
    }
    zotero.state.lock().unwrap().fault = None;
    lsp.refresh();
    lsp.finish();
}

#[test]
fn server_identity_change_even_on_304_replaces_the_old_library() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    let mut lsp = Lsp::start(&zotero.endpoint, &tmp.path().join("cache"));
    lsp.open("@li2025 @different");
    assert!(
        lsp.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("different")
    );
    {
        let mut library = zotero.state.lock().unwrap();
        library.server_id = "new-library";
        library.items = vec![
            json!({"key":"PAPER001","itemType":"book","citationKey":"different","title":"Replacement","version":1}),
        ];
    }
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    assert!(
        lsp.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("li2025")
    );
    assert!(lsp.request("textDocument/hover", cursor(0, 3)).is_null());
    lsp.finish();
}

#[test]
fn cancellation_and_body_timeout_release_the_request_and_keep_editor_reads_live() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let zotero = Zotero::start();
    let mut lsp = Lsp::start(&zotero.endpoint, &cache);
    lsp.open("@li2025 @missing");
    lsp.diagnostics(1);
    let snapshot = std::fs::read(&cache).unwrap();
    for count in 1..=2 {
        zotero.state.lock().unwrap().fault = Some(Fault::StalledBody);
        let id = lsp.begin(
            "workspace/executeCommand",
            json!({"command":"zotero.refresh"}),
        );
        wait_for(|| zotero.state.lock().unwrap().stalled == count);
        let hover = lsp.request("textDocument/hover", cursor(0, 3));
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("量子材料")
        );
        assert_eq!(zotero.state.lock().unwrap().disconnected, count - 1);
        if count == 1 {
            lsp.notify("$/cancelRequest", json!({"id":id}));
            assert_eq!(lsp.response(id)["error"]["code"], -32800);
        } else {
            assert_eq!(lsp.response(id)["error"]["code"], -32603);
        }
        wait_for(|| zotero.state.lock().unwrap().disconnected == count);
        assert_eq!(std::fs::read(&cache).unwrap(), snapshot);
        lsp.refresh();
    }
    lsp.finish();
}

#[cfg(unix)]
#[test]
fn commands_pass_one_validated_scoped_uri_to_the_platform_opener() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let output = tmp.path().join("opened");
    for name in ["rundll32.exe", "xdg-open", "open"] {
        let path = tmp.path().join(name);
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"${0%/*}/opened\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let zotero = Zotero::start();
    let mut lsp = Lsp::start(&zotero.endpoint, &tmp.path().join("cache"));
    lsp.refresh();
    for (command, key, expected) in [
        ("zotero.openPdf", GROUP_PDF, GROUP_PDF),
        ("zotero.openItem", GROUP_SELECT, GROUP_SELECT),
        (
            "zotero.openPdf",
            "li2025",
            "zotero://open-pdf/library/items/PDF00001",
        ),
        ("zotero.openItem", "PAPER001", SELECT),
    ] {
        let result = lsp.request(
            "workspace/executeCommand",
            json!({"command":command, "arguments":[key]}),
        );
        assert_eq!(result, expected);
        let args = std::fs::read_to_string(&output).unwrap();
        assert_eq!(args.lines().last(), Some(expected));
        std::fs::remove_file(&output).unwrap();
    }
    let id = lsp.begin(
        "workspace/executeCommand",
        json!({"command":"zotero.openPdf", "arguments":[format!("{GROUP_PDF}&cmd=evil")]}),
    );
    assert_eq!(lsp.response(id)["error"]["code"], -32602);
    let id = lsp.begin(
        "workspace/executeCommand",
        json!({"command":"zotero.openItem", "arguments":[GROUP_PDF]}),
    );
    assert_eq!(lsp.response(id)["error"]["code"], -32602);
    assert!(!output.exists());
    lsp.finish();
}

#[test]
fn citation_navigation_uses_exact_utf16_spans_and_declared_bibliographies() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    let mut lsp = Lsp::start(&zotero.endpoint, &tmp.path().join("cache"));
    lsp.refresh();
    let bib = tmp.path().join("文 献.bib");
    std::fs::write(&bib, "% @book{li2025,}\r\n@article{li2025, title={A}}\r\n").unwrap();
    let bib_uri = reqwest::Url::from_file_path(bib.canonicalize().unwrap()).unwrap();
    for (syntax, declaration, citation) in [
        (
            "latex",
            "\\bibliography{missing,文 献}",
            "\\cite{li2025,missing,li2025}",
        ),
        (
            "latex",
            "\\addbibresource{文 献.bib}",
            "\\citep{li2025,missing,li2025}",
        ),
        (
            "typst",
            "#bibliography(\"文 献.bib\")",
            "@li2025 #cite(<missing>) @li2025",
        ),
        (
            "markdown",
            "---\nbibliography: '文 献.bib'\n---",
            "[@li2025; @missing; @li2025]",
        ),
    ] {
        let path = tmp.path().join(format!("draft #{syntax}"));
        let uri = reqwest::Url::from_file_path(path).unwrap().to_string();
        let line = declaration.lines().count();
        let body = format!("𠀀 文 {citation}");
        let doc = json!({"uri":uri});
        lsp.notify(
            "textDocument/didOpen",
            json!({"textDocument":{
                "uri":uri,"languageId":syntax,"version":1,"text":format!("{declaration}\r\n{body}")
            }}),
        );
        let message = lsp.next();
        assert_eq!(message["params"]["uri"], uri, "{message}");
        let symbols = lsp.request("textDocument/documentSymbol", json!({"textDocument":doc}));
        let symbols = symbols.as_array().unwrap();
        assert_eq!(
            symbols.iter().map(|s| &s["name"]).collect::<Vec<_>>(),
            ["li2025", "missing", "li2025"]
        );
        assert_eq!(symbols[0]["detail"], "李明 (2025) · 量子材料");
        assert_eq!(symbols[1]["detail"], "[unresolved]");
        let ranges: Vec<_> = body.match_indices("li2025").map(|(offset, _)| {
            let col = body[..offset].encode_utf16().count();
            json!({"start":{"line":line,"character":col}, "end":{"line":line,"character":col+6}})
        }).collect();
        assert_eq!(symbols[0]["selectionRange"], ranges[0]);
        assert_eq!(symbols[2]["range"], ranges[1]);
        let at = json!({"textDocument":doc,"position":ranges[0]["start"]});
        let mut query = at.clone();
        query["context"] = json!({"includeDeclaration":true});
        let refs = lsp.request("textDocument/references", query);
        assert_eq!(
            refs,
            json!([{"uri":uri,"range":ranges[0]},{"uri":uri,"range":ranges[1]}])
        );
        let highlights = lsp.request("textDocument/documentHighlight", at.clone());
        assert_eq!(
            highlights,
            json!([{"range":ranges[0],"kind":2},{"range":ranges[1],"kind":2}])
        );
        assert_eq!(
            lsp.request("textDocument/definition", at.clone()),
            json!({
                "uri":bib_uri.as_str(), "range":{"start":{"line":1,"character":9},"end":{"line":1,"character":15}}
            })
        );
        let miss = json!({"textDocument":doc,"position":symbols[1]["range"]["start"]});
        assert!(lsp.request("textDocument/definition", miss).is_null());
        lsp.notify(
            "textDocument/didChange",
            json!({
                "textDocument":{"uri":uri,"version":2},
                "contentChanges":[{"text":format!("{}{body}", "\n".repeat(line))}]
            }),
        );
        assert_eq!(lsp.next()["params"]["version"], 2);
        assert!(lsp.request("textDocument/definition", at).is_null());
        lsp.notify("textDocument/didClose", json!({"textDocument":doc}));
        assert_eq!(lsp.next()["params"]["diagnostics"], json!([]));
    }
    lsp.finish();
}

#[test]
fn references_and_outline_work_without_an_index_and_ignore_non_citations() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    zotero.state.lock().unwrap().unavailable = true;
    let mut lsp = Lsp::start(&zotero.endpoint, &tmp.path().join("cache"));
    lsp.open("@key `@key` @keySuffix\n[@key] name@key.org\n@KEY");
    lsp.diagnostics(0);
    let symbols = lsp.request(
        "textDocument/documentSymbol",
        json!({"textDocument":{"uri":DOC}}),
    );
    assert_eq!(symbols.as_array().unwrap().len(), 4);
    assert_eq!(symbols[0]["detail"], "[unresolved]");
    let mut query = cursor(0, 0);
    query["context"] = json!({"includeDeclaration":false});
    let refs = lsp.request("textDocument/references", query);
    assert_eq!(refs.as_array().unwrap().len(), 2);
    assert_eq!(refs[1]["range"]["start"], json!({"line":1,"character":2}));
    assert!(
        lsp.request("textDocument/definition", cursor(0, 1))
            .is_null()
    );
    assert!(
        lsp.request("textDocument/documentHighlight", cursor(0, 8))
            .is_null()
    );
    lsp.finish();
}

fn group_fixture(version: u64, key: &str) -> Library {
    let mut items = (0..100)
        .map(|i| {
            json!({
                "key":format!("FILL{i:04}"), "itemType":"attachment", "version":1
            })
        })
        .collect::<Vec<_>>();
    items.push(
        json!({"key":"PAPER001","itemType":"journalArticle","citationKey":key,
        "title":format!("{key} original"),"version":version}),
    );
    Library::new(version, items)
}

#[test]
fn discovery_and_deltas_isolate_failed_groups_deletions_and_offline_selections() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let zotero = Zotero::start();
    {
        let mut root = zotero.state.lock().unwrap();
        root.groups.insert(42, group_fixture(7, "alpha"));
        root.groups.insert(77, group_fixture(19, "beta"));
    }
    let endpoint = &zotero.endpoint;
    let mut default = Lsp::start(endpoint, &cache);
    default.open("@li2025 @alpha @beta");
    default.diagnostics(2);
    default.finish();
    {
        let root = zotero.state.lock().unwrap();
        assert_eq!(root.discoveries, 0);
        assert!(root.groups.values().all(|g| g.item_pages == 0));
    }
    let mut lsp = Lsp::with_flags(endpoint, &cache, "0", Value::Null, &["--include-groups"]);
    lsp.open("@li2025\n@alpha\n@beta\n@dead");
    lsp.diagnostics(1);
    let urls = lsp.request(
        "textDocument/documentLink",
        json!({"textDocument":{"uri":DOC}}),
    );
    assert_eq!(urls[0]["target"], SELECT);
    assert_eq!(urls[1]["target"], GROUP_SELECT);
    assert_eq!(
        urls[2]["target"],
        "zotero://select/groups/77/items/PAPER001"
    );
    {
        let mut root = zotero.state.lock().unwrap();
        assert_eq!(root.discoveries, 2);
        assert!(root.groups.values().all(|g| g.item_pages == 1));
        root.version = 2;
        root.items.retain(|r| r["key"] != "PAPER001");
        root.groups.get_mut(&42).unwrap().unavailable = true;
        let beta = root.groups.get_mut(&77).unwrap();
        beta.version = 20;
        let item = beta.items.last_mut().unwrap();
        item["title"] = json!("new beta");
        item["version"] = json!(20);
    }
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    let warnings = lsp.diagnostics(2);
    assert!(warnings[0]["message"].as_str().unwrap().contains("li2025"));
    for (line, title) in [(1, "alpha original"), (2, "new beta")] {
        let hover = lsp.request("textDocument/hover", cursor(line, 2));
        assert!(hover["contents"]["value"].as_str().unwrap().contains(title));
    }
    {
        let mut root = zotero.state.lock().unwrap();
        assert_eq!(root.deltas, [1]);
        assert_eq!(root.groups[&42].deltas, [7]);
        assert_eq!(root.groups[&42].failures, 1);
        assert_eq!(root.groups[&77].deltas, [19]);
        assert!(root.groups[&77].key_pages > 0);
        root.groups.get_mut(&42).unwrap().unavailable = false;
        root.groups.get_mut(&77).unwrap().unavailable = true;
    }
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    wait_for(|| zotero.state.lock().unwrap().groups[&77].failures == 1);
    {
        let root = zotero.state.lock().unwrap();
        assert_eq!(root.groups[&42].not_modified, 1);
        assert_eq!(root.groups[&77].deltas, [19, 20]);
    }
    lsp.finish();
    let options = json!({"zotero":{"includeGroups":true,"groupIds":[77]}});
    let mut selected = Lsp::configured(endpoint, &cache, "0", options);
    selected.open("@alpha @beta");
    assert!(
        selected.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("alpha")
    );
    assert!(
        selected.request("textDocument/hover", cursor(0, 9))["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("new beta")
    );
    wait_for(|| zotero.state.lock().unwrap().groups[&77].failures == 2);
    assert_eq!(zotero.state.lock().unwrap().discoveries, 6);
    selected.finish();
    zotero.state.lock().unwrap().unavailable = true;
    let mut offline = Lsp::with_flags(
        endpoint,
        &cache,
        "0",
        Value::Null,
        &["--group-ids", "42,77"],
    );
    offline.open("@alpha @beta @li2025");
    assert!(
        offline.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("li2025")
    );
    wait_for(|| zotero.state.lock().unwrap().failures == 1);
    offline.finish();
    let mut private = Lsp::with_flags(
        endpoint,
        &cache,
        "0",
        json!({"include_groups":false}),
        &["--group-ids", "42"],
    );
    private.open("@alpha @beta");
    private.diagnostics(2);
    assert!(
        private
            .request("textDocument/hover", cursor(0, 3))
            .is_null()
    );
    wait_for(|| zotero.state.lock().unwrap().failures == 2);
    private.finish();
}

#[test]
fn a_bad_group_envelope_cannot_overwrite_a_personal_item_and_departed_groups_are_pruned() {
    let tmp = tempfile::tempdir().unwrap();
    let zotero = Zotero::start();
    {
        let mut root = zotero.state.lock().unwrap();
        let mut bad = group_fixture(2, "wrong");
        bad.items.last_mut().unwrap()["library"] = json!({"type":"user","id":123});
        root.groups.insert(42, bad);
        root.groups.insert(77, group_fixture(4, "ok"));
    }
    let cache = tmp.path().join("cache");
    let options = json!({"include_groups":true});
    let mut lsp = Lsp::configured(&zotero.endpoint, &cache, "0", options.clone());
    lsp.open("@wrong @li2025 @ok");
    assert!(
        lsp.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("wrong")
    );
    assert_eq!(
        lsp.actions(0, 10)[0]["command"]["arguments"][0],
        "zotero://open-pdf/library/items/PDF00001"
    );
    zotero.state.lock().unwrap().groups.clear();
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    assert!(
        lsp.diagnostics(2)[1]["message"]
            .as_str()
            .unwrap()
            .contains("ok")
    );
    lsp.finish();
    zotero.state.lock().unwrap().unavailable = true;
    let mut offline = Lsp::configured(&zotero.endpoint, &cache, "0", options);
    offline.open("@ok @li2025");
    assert!(
        offline.diagnostics(1)[0]["message"]
            .as_str()
            .unwrap()
            .contains("ok")
    );
    wait_for(|| zotero.state.lock().unwrap().failures == 1);
    offline.finish();
}
