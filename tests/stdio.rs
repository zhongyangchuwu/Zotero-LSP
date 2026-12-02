use std::io::{BufRead, BufReader, Write};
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

struct Library {
    version: u64,
    items: Vec<Value>,
    unavailable: bool,
    failures: u32,
    not_modified: u32,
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
            json!({"key":"PAPER001", "itemType":"journalArticle", "citationKey":"li2025", "title":"量子材料", "date":"2025", "creators":[{"lastName":"李明"}], "extra":"Stage: Reading", "version":1}),
            json!({"key":"PAPER002", "itemType":"book", "extra":"Citation Key: oldBook", "title":"Old book", "version":1}),
            json!({"key":"PAPER003", "itemType":"book", "citationKey":"test-case_2026:proof", "title":"Punctuated citekey", "version":1}),
            json!({"key":"PDF00001", "itemType":"attachment", "parentItem":"PAPER001", "contentType":"application/pdf", "version":1}),
            json!({"key":"ANNOT001", "itemType":"annotation", "parentItem":"PDF00001", "annotationType":"highlight", "annotationText":"关键结论", "annotationComment":"Context", "annotationPageLabel":"iv", "annotationPosition":"{\"pageIndex\":2}", "version":1}),
        ]);
        let state = Arc::new(Mutex::new(Library {
            version: 1,
            items,
            unavailable: false,
            failures: 0,
            not_modified: 0,
        }));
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
    reader.read_line(&mut line).unwrap();
    let request = line.clone();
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
    assert_eq!(url.path(), "/api/users/0/items");
    let query = url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    let number = |key: &str| query.get(key).and_then(|n| n.parse::<usize>().ok());
    let mut library = state.lock().unwrap();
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
        write!(stream, "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nLast-Modified-Version: {}\r\nZotero-Server-ID: fixture\r\n\r\n", library.version).unwrap();
        return;
    }
    let results = library
        .items
        .iter()
        .filter(|i| match query.get("itemType").map(|v| v.as_ref()) {
            Some("annotation") => i["itemType"] == "annotation",
            Some("-note") => i["itemType"] != "note" && i["itemType"] != "annotation",
            other => panic!("unexpected item type filter: {other:?}"),
        })
        .filter(|i| number("since").is_none_or(|v| i["version"].as_u64().unwrap() > v as u64))
        .collect::<Vec<_>>();
    let total = results.len();
    let body = if query.get("format").is_some_and(|v| v == "keys") {
        results
            .iter()
            .map(|i| i["key"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        Value::Array(
            results
                .into_iter()
                .skip(number("start").unwrap_or(0))
                .take(number("limit").unwrap_or(total))
                .map(|i| json!({"data":i}))
                .collect(),
        )
        .to_string()
    };
    write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nLast-Modified-Version: {}\r\nZotero-Server-ID: fixture\r\nTotal-Results: {total}\r\n\r\n{body}", body.len(), library.version).unwrap();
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_zotero-lsp"))
            .args([
                "--endpoint",
                endpoint,
                "--refresh-seconds",
                seconds,
                "--cache",
            ])
            .arg(cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            use std::io::Read;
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
            json!({"capabilities":{"workspace":{"workspaceEdit":{"documentChanges":true}}}}),
        );
        assert_eq!(init["capabilities"]["positionEncoding"], "utf-16");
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
        self.id += 1;
        self.send(&json!({"jsonrpc":"2.0", "id":self.id, "method":method, "params":params}));
        loop {
            let msg = self.next();
            if msg["id"] == self.id {
                assert!(msg.get("error").is_none(), "{method}: {msg}");
                return msg["result"].clone();
            }
        }
    }

    fn open(&mut self, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{"uri":DOC,"languageId":"markdown","version":1,"text":text}}),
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

    let diagnostics = lsp.diagnostics(2);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        json!({"line":0,"character":5})
    );
    assert_eq!(diagnostics[0]["severity"], 4);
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
    assert!(card.contains("量子材料") && card.contains("Reading") && card.contains(SELECT));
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

    let actions = lsp.request("textDocument/codeAction", json!({"textDocument":{"uri":DOC},"range":{"start":{"line":1,"character":4},"end":{"line":1,"character":4}},"context":{"diagnostics":[]}}));
    let actions = actions.as_array().unwrap();
    assert!(
        actions
            .iter()
            .any(|a| a["command"] == "zotero.openPdf" && a["arguments"][0] == "PAPER001")
    );
    assert!(actions.iter().any(|a| a["command"] == "zotero.openItem"));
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

    let linked_actions = lsp.request("textDocument/codeAction", json!({"textDocument":{"uri":DOC},"range":{"start":{"line":5,"character":8},"end":{"line":5,"character":8}},"context":{"diagnostics":[]}}));
    assert!(
        linked_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["command"] == "zotero.openPdf"
                && action["arguments"] == json!([PDF]))
    );

    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    wait_for(|| zotero.state.lock().unwrap().not_modified == 1);

    {
        let mut state = zotero.state.lock().unwrap();
        state.version = 2;
        state.items.retain(|item| item["key"] != "PAPER002");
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
    let diagnostics = lsp.diagnostics(3);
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
    lsp.request(
        "workspace/executeCommand",
        json!({"command":"zotero.refresh"}),
    );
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
    lsp.request(
        "workspace/executeCommand",
        json!({"command":"zotero.refresh"}),
    );
    let card = lsp.request("textDocument/hover", cursor(0, 4));
    assert!(card["contents"]["value"].as_str().unwrap().contains(SELECT));
    lsp.notify("textDocument/didSave", json!({"textDocument":{"uri":DOC}}));
    wait_for(|| zotero.state.lock().unwrap().not_modified > 0);
    lsp.finish();
}
