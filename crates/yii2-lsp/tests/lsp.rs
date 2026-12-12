//! End-to-end tests: run the `yii2-lsp` binary and talk LSP to it over stdio.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn uri(path: &Path) -> String {
    yii2_lsp::uri::from_path(path).expect("file URI").to_string()
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: i64,
}

impl Client {
    fn start() -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_yii2-lsp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start yii2-lsp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("Content-Length: ") {
                        len = v.parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                if tx.send(serde_json::from_slice(&body).unwrap()).is_err() {
                    return;
                }
            }
        });
        Client { child, stdin, rx, next_id: 1 }
    }

    fn write(&mut self, msg: Value) {
        let body = msg.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request and waits for its response, answering any requests
    /// the server makes in between (e.g. `client/registerCapability`).
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = self.rx.recv_timeout(left).expect("no response from server");
            if msg.get("method").is_some() {
                if let Some(req_id) = msg.get("id") {
                    let reply = json!({"jsonrpc": "2.0", "id": req_id, "result": null});
                    self.write(reply);
                }
                continue;
            }
            if msg["id"] == json!(id) {
                assert!(msg.get("error").is_none(), "{method} failed: {msg}");
                return msg["result"].clone();
            }
        }
    }

    /// Repeats a request until it returns something other than `null`
    /// (the project model is built in the background after `initialize`).
    fn request_until(&mut self, method: &str, params: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let r = self.request(method, params.clone());
            if !r.is_null() || Instant::now() > deadline {
                return r;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn initialize(&mut self, root: &Path) -> Value {
        let r = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": uri(root),
                "capabilities": {
                    "general": {"positionEncodings": ["utf-8", "utf-16"]},
                    "textDocument": {"completion": {"dynamicRegistration": true}},
                    "workspace": {"didChangeWatchedFiles": {"dynamicRegistration": true}}
                },
                "workspaceFolders": [{"uri": uri(root), "name": "fixture"}]
            }),
        );
        self.notify("initialized", json!({}));
        r
    }

    fn open(&mut self, path: &Path) -> String {
        let text = std::fs::read_to_string(path).unwrap();
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri(path), "languageId": "php", "version": 1, "text": text}}),
        );
        text
    }

    fn shutdown(mut self) {
        self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                assert!(status.success());
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        panic!("server did not exit");
    }
}

/// Line/character (UTF-8 = byte column, same as UTF-16 for ASCII fixtures).
fn position_of(text: &str, needle: &str, extra: usize) -> Value {
    let off = text.find(needle).unwrap_or_else(|| panic!("{needle} not found")) + extra;
    let line = text[..off].matches('\n').count();
    let col = off - text[..off].rfind('\n').map_or(0, |i| i + 1);
    json!({"line": line, "character": col})
}

#[test]
fn features_in_a_yii2_project() {
    let root = fixture("basic");
    let mut c = Client::start();
    let init = c.initialize(&root);
    let caps = &init["capabilities"];
    assert_eq!(caps["positionEncoding"], "utf-8");
    assert!(caps["completionProvider"].is_object());
    assert_eq!(caps["hoverProvider"], true);
    assert_eq!(caps["definitionProvider"], true);
    // Features that Zed only sends to the primary server stay off.
    for cap in ["renameProvider", "documentSymbolProvider", "documentHighlightProvider", "documentFormattingProvider"] {
        assert!(caps.get(cap).is_none(), "{cap} must not be advertised");
    }

    let file = root.join("controllers/SiteController.php");
    let text = c.open(&file);
    let doc = json!({"uri": uri(&file)});

    let pos = position_of(&text, "Yii::$app->settings", "Yii::$app->".len());
    let list = c.request_until("textDocument/completion", json!({"textDocument": doc, "position": pos}));
    let labels: Vec<&str> = list["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap()).collect();
    assert!(labels.contains(&"settings"), "{labels:?}");
    assert!(!labels.contains(&"cache"), "stock properties are left to other servers: {labels:?}");

    let pos = position_of(&text, "Yii::$app->settings", "Yii::$app->se".len());
    let hover = c.request("textDocument/hover", json!({"textDocument": doc, "position": pos}));
    let md = hover["contents"]["value"].as_str().unwrap();
    assert!(md.contains("app\\components\\Settings"), "{md}");

    let def = c.request("textDocument/definition", json!({"textDocument": doc, "position": pos}));
    let locs = def.as_array().unwrap();
    assert_eq!(locs.len(), 1);
    assert!(locs[0]["uri"].as_str().unwrap().ends_with("config/web.php"));

    // `cache` is a stock property, but its configured class is still news.
    let pos = position_of(&text, "Yii::$app->cache", "Yii::$app->ca".len());
    let hover = c.request("textDocument/hover", json!({"textDocument": doc, "position": pos}));
    let md = hover["contents"]["value"].as_str().unwrap();
    assert!(md.contains("FileCache"), "{md}");

    // Not inside `Yii::$app->...`: nothing.
    let pos = position_of(&text, "$this->render", 2);
    let hover = c.request("textDocument/hover", json!({"textDocument": doc, "position": pos}));
    assert!(hover.is_null(), "{hover}");

    c.notify("textDocument/didClose", json!({"textDocument": doc}));
    c.shutdown();
}

#[test]
fn silent_outside_yii2() {
    let root = fixture("mixed/new");
    let mut c = Client::start();
    let init = c.initialize(&root);
    let caps = &init["capabilities"];
    for cap in ["completionProvider", "hoverProvider", "definitionProvider"] {
        assert!(caps.get(cap).is_none(), "{cap} advertised in a Yii 3 project");
    }
    c.shutdown();
}

#[test]
fn yii1_file_in_mixed_repo_gets_nothing() {
    let root = fixture("mixed");
    let mut c = Client::start();
    let init = c.initialize(&root);
    assert!(init["capabilities"]["completionProvider"].is_object());

    // Make sure the model is ready by asking in the Yii 2 app first.
    let yii2 = root.join("app/controllers/SiteController.php");
    let text = c.open(&yii2);
    let pos = position_of(&text, "Yii::$app->payments", "Yii::$app->".len());
    let list =
        c.request_until("textDocument/completion", json!({"textDocument": {"uri": uri(&yii2)}, "position": pos}));
    assert!(!list.is_null());

    let yii1 = root.join("legacy/protected/views/site/index.php");
    let text = c.open(&yii1);
    let pos = position_of(&text, "Yii::$app->legacyThing", "Yii::$app->".len());
    let r = c.request("textDocument/completion", json!({"textDocument": {"uri": uri(&yii1)}, "position": pos}));
    assert!(r.is_null(), "Yii 1 file got completions: {r}");
    c.shutdown();
}
