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
    /// Notifications from the server seen so far.
    notes: Vec<Value>,
    options: Value,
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
        Client { child, stdin, rx, next_id: 1, notes: vec![], options: json!({"stubs": {"write": false}}) }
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
                } else {
                    self.notes.push(msg);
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
        self.initialize_with(root, json!(["utf-8", "utf-16"]))
    }

    /// `initialize` offering only the given position encodings.
    fn initialize_with(&mut self, root: &Path, encodings: Value) -> Value {
        let r = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": uri(root),
                "capabilities": {
                    "general": {"positionEncodings": encodings},
                    "textDocument": {"completion": {"dynamicRegistration": true}},
                    "workspace": {
                        "didChangeWatchedFiles": {"dynamicRegistration": true},
                        "workspaceEdit": {"documentChanges": true, "resourceOperations": ["create"]}
                    }
                },
                "workspaceFolders": [{"uri": uri(root), "name": "fixture"}],
                "initializationOptions": self.options.clone()
            }),
        );
        self.notify("initialized", json!({}));
        r
    }

    fn open(&mut self, path: &Path) -> String {
        let text = std::fs::read_to_string(path).unwrap();
        self.open_text(path, &text);
        text
    }

    fn open_text(&mut self, path: &Path, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri(path), "languageId": "php", "version": 1, "text": text}}),
        );
    }

    /// Sends a request and returns the whole response, error or not.
    fn request_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = self.rx.recv_timeout(left).expect("no response from server");
            if msg.get("method").is_some() {
                if let Some(req_id) = msg.get("id") {
                    self.write(json!({"jsonrpc": "2.0", "id": req_id, "result": null}));
                } else {
                    self.notes.push(msg);
                }
                continue;
            }
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    }

    /// Waits for the newest `publishDiagnostics` for `path` that has at least
    /// `min` entries, and returns the diagnostics.
    fn diagnostics(&mut self, path: &Path, min: usize) -> Vec<Value> {
        let want = uri(path);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let found = self
                .notes
                .iter()
                .rev()
                .find(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == want.as_str())
                .map(|n| n["params"]["diagnostics"].as_array().cloned().unwrap_or_default());
            if let Some(d) = &found {
                if d.len() >= min || Instant::now() > deadline {
                    return d.clone();
                }
            }
            if Instant::now() > deadline {
                return found.unwrap_or_default();
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(msg) if msg.get("id").is_none() => self.notes.push(msg),
                Ok(msg) => {
                    let reply = json!({"jsonrpc": "2.0", "id": msg["id"], "result": null});
                    self.write(reply);
                }
                Err(_) => {}
            }
        }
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

fn labels(list: &Value) -> Vec<String> {
    let items = if list.is_array() { list.as_array() } else { list["items"].as_array() };
    items.map(|v| v.iter().map(|i| i["label"].as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

fn complete_at(c: &mut Client, path: &Path, text: &str, needle: &str, extra: usize) -> Vec<String> {
    let pos = position_of(text, needle, extra);
    labels(&c.request_until("textDocument/completion", json!({"textDocument": {"uri": uri(path)}, "position": pos})))
}

fn hover_at(c: &mut Client, path: &Path, text: &str, needle: &str, extra: usize) -> String {
    let pos = position_of(text, needle, extra);
    let h = c.request("textDocument/hover", json!({"textDocument": {"uri": uri(path)}, "position": pos}));
    h["contents"]["value"].as_str().unwrap_or("").to_string()
}

fn definition_at(c: &mut Client, path: &Path, text: &str, needle: &str, extra: usize) -> Vec<String> {
    let pos = position_of(text, needle, extra);
    let d = c.request("textDocument/definition", json!({"textDocument": {"uri": uri(path)}, "position": pos}));
    d.as_array().map(|a| a.iter().map(|l| l["uri"].as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

fn codes(diags: &[Value]) -> Vec<String> {
    diags
        .iter()
        .map(|d| format!("{}:{}", d["code"].as_str().unwrap_or(""), d["message"].as_str().unwrap_or("")))
        .collect()
}

#[test]
fn views_routes_params_and_aliases() {
    let root = fixture("basic");
    let mut c = Client::start();
    let init = c.initialize(&root);
    let caps = &init["capabilities"];
    assert!(caps["documentLinkProvider"].is_object());
    assert!(caps["codeActionProvider"].is_object());
    assert_eq!(caps["workspaceSymbolProvider"], true);

    let ctl = root.join("controllers/SiteController.php");
    let text = c.open(&ctl);

    // Views: completion, definition, missing-view diagnostic and quick fix.
    let l = complete_at(&mut c, &ctl, &text, "render('about'", "render('".len());
    assert!(l.contains(&"about".to_string()) && l.contains(&"contact".to_string()), "{l:?}");
    let d = definition_at(&mut c, &ctl, &text, "render('contact'", "render('co".len());
    assert!(d.iter().any(|u| u.ends_with("views/site/contact.php")), "{d:?}");

    // Routes.
    let l = complete_at(&mut c, &ctl, &text, "['site/index']", "['site/".len());
    for r in ["site/about", "site/contact", "site/error", "site/index"] {
        assert!(l.contains(&r.to_string()), "{r} missing: {l:?}");
    }
    let d = definition_at(&mut c, &ctl, &text, "['site/index']", "['site/in".len());
    assert!(d.iter().any(|u| u.ends_with("controllers/SiteController.php")), "{d:?}");

    // Params.
    let l = complete_at(&mut c, &ctl, &text, "params['adminEmail']", "params['".len());
    assert!(l.contains(&"adminEmail".to_string()) && l.contains(&"senderName".to_string()), "{l:?}");
    let md = hover_at(&mut c, &ctl, &text, "params['adminEmail']", "params['ad".len());
    assert!(md.contains("admin@example.com"), "{md}");

    // Attributes in a condition.
    let l = complete_at(&mut c, &ctl, &text, "['slug' => 'about']", "['".len());
    assert!(l.contains(&"slug".to_string()) && l.contains(&"title".to_string()), "{l:?}");
    assert!(!l.contains(&"draft".to_string()), "dropped column offered: {l:?}");

    let diags = c.diagnostics(&ctl, 2);
    let found = codes(&diags);
    assert!(found.iter().any(|d| d.starts_with("view-not-found:")), "{found:?}");
    assert!(found.iter().any(|d| d.starts_with("unknown-route:") && d.contains("site/nowhere")), "{found:?}");
    assert!(found.iter().any(|d| d.starts_with("view-unused-param:") && d.contains("$email")), "{found:?}");
    assert_eq!(found.len(), 3, "{found:?}");

    let missing = diags.iter().find(|d| d["code"] == "view-not-found").unwrap();
    let actions = c.request(
        "textDocument/codeAction",
        json!({"textDocument": {"uri": uri(&ctl)}, "range": missing["range"], "context": {"diagnostics": [missing]}}),
    );
    let titles: Vec<&str> = actions.as_array().unwrap().iter().map(|a| a["title"].as_str().unwrap()).collect();
    assert!(titles.iter().any(|t| t.contains("missing-view")), "{titles:?}");
    let fix =
        actions.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().contains("missing-view")).unwrap();
    let ops = fix["edit"]["documentChanges"].as_array().unwrap();
    assert_eq!(ops[0]["kind"], "create");
    assert!(ops[0]["uri"].as_str().unwrap().ends_with("views/site/missing-view.php"));
    let content = ops[1]["edits"][0]["newText"].as_str().unwrap();
    assert!(content.contains("@var") && content.contains("$url"), "{content}");

    // Aliases in a view.
    let view = root.join("views/site/about.php");
    let vtext = c.open(&view);
    let md = hover_at(&mut c, &view, &vtext, "@uploads/logo", 3);
    assert!(md.contains("web/uploads"), "{md}");

    // Workspace symbols.
    let syms = c.request("workspace/symbol", json!({"query": "post"}));
    let names: Vec<&str> = syms.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.iter().any(|n| n.contains("post")), "{names:?}");

    c.shutdown();
}

#[test]
fn model_attributes() {
    let root = fixture("basic");
    let mut c = Client::start();
    c.initialize(&root);

    let post = root.join("models/Post.php");
    let text = c.open(&post);
    let l = complete_at(&mut c, &post, &text, "[['title', 'body'], 'required']", "[['".len());
    for a in ["id", "title", "body", "author_id", "slug"] {
        assert!(l.contains(&a.to_string()), "{a} missing: {l:?}");
    }
    assert!(!l.contains(&"draft".to_string()), "{l:?}");
    let md = hover_at(&mut c, &post, &text, "'author_id' => 'Author'", 3);
    assert!(md.contains("author_id") && md.contains("int"), "{md}");
    let d = definition_at(&mut c, &post, &text, "[['title', 'body']", "[['ti".len());
    assert!(d.iter().any(|u| u.contains("m240101_000000_create_user_and_post")), "{d:?}");
    let l = complete_at(&mut c, &post, &text, "'required'", 1);
    assert!(l.contains(&"required".to_string()) && l.contains(&"email".to_string()), "{l:?}");

    let diags = codes(&c.diagnostics(&post, 1));
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(diags[0].starts_with("unknown-attribute:") && diags[0].contains("titel"), "{diags:?}");

    // `$form->field($model, '...')` in a view with `@var`.
    let view = root.join("views/site/contact.php");
    let vtext = c.open(&view);
    let l = complete_at(&mut c, &view, &vtext, "field($model, 'email')", "field($model, '".len());
    assert!(l.contains(&"email".to_string()) && l.contains(&"name".to_string()), "{l:?}");
    let l = complete_at(&mut c, &view, &vtext, "['site/contact']", "['".len());
    assert!(l.contains(&"site/contact".to_string()), "{l:?}");
    // The server sends nothing for a clean file it never reported on.
    let view_uri = uri(&view);
    assert!(
        !c.notes.iter().any(|n| n["params"]["uri"] == view_uri.as_str()
            && n["params"]["diagnostics"].as_array().is_some_and(|d| !d.is_empty())),
        "clean view got diagnostics"
    );

    // `$post->` gets columns and relations that the class does not declare.
    let user = root.join("models/User.php");
    let utext = c.open(&user);
    let pos = position_of(&utext, "$this->auth_key;", "$this->".len());
    let l =
        labels(&c.request("textDocument/completion", json!({"textDocument": {"uri": uri(&user)}, "position": pos})));
    for m in ["auth_key", "username", "posts"] {
        assert!(l.contains(&m.to_string()), "{m} missing: {l:?}");
    }
    c.shutdown();
}

/// Copies a fixture into a fresh temporary folder.
fn temp_copy(name: &str) -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                copy(&p, &to.join(e.file_name()));
            } else {
                std::fs::copy(&p, to.join(e.file_name())).unwrap();
            }
        }
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("yii2-lsp-test-{}-{stamp}", std::process::id()));
    copy(&fixture(name), &dir);
    dir
}

#[test]
fn stub_file_is_written() {
    let root = temp_copy("basic");
    let mut c = Client::start();
    c.options = json!({});
    c.initialize(&root);
    let name = root.file_name().unwrap().to_str().unwrap().to_string();
    let base = root.join(".zed/.yii2-lsp");
    let file = base.join(&name).join("_ide_helper.php");
    let shared = base.join("_ide_helper.php");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(file.exists() && shared.exists()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let stub = std::fs::read_to_string(&file).expect("stub file");
    assert!(stub.contains("@property \\app\\components\\Settings $settings"), "{stub}");
    assert!(stub.contains("@property \\app\\models\\User|null $identity"), "{stub}");
    let shared = std::fs::read_to_string(&shared).expect("shared file");
    assert!(shared.contains("class Yii extends \\yii\\BaseYii"), "{shared}");
    assert!(shared.contains("@return T") && shared.contains("public static function createObject("), "{shared}");
    let meta = std::fs::read_to_string(base.join(".phpstorm.meta.php")).expect("meta file");
    assert!(meta.contains("override(\\yii\\BaseYii::createObject(0), map(['' => '@']));"), "{meta}");
    assert_eq!(std::fs::read_to_string(base.join(".gitignore")).unwrap(), "*\n");
    assert!(!root.join(".yii2-lsp").exists());
    c.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn translations() {
    let root = fixture("basic");
    let mut c = Client::start();
    c.options = json!({"stubs": {"write": false}, "diagnostics": {"missing-translation": "warning"}});
    c.initialize(&root);
    let view = root.join("views/site/index.php");
    let text = c.open(&view);

    let l = complete_at(&mut c, &view, &text, "Yii::t('app', 'Hello')", "Yii::t('".len());
    assert!(l.contains(&"app".to_string()), "{l:?}");
    let l = complete_at(&mut c, &view, &text, "Yii::t('app', 'Hello')", "Yii::t('app', '".len());
    assert!(l.contains(&"Hello".to_string()) && l.contains(&"Contact us".to_string()), "{l:?}");
    let md = hover_at(&mut c, &view, &text, "'Hello'", 2);
    assert!(md.contains("Salom") && md.contains("Привет"), "{md}");
    let d = definition_at(&mut c, &view, &text, "'Hello'", 2);
    assert_eq!(d.len(), 2, "{d:?}");

    let diags = codes(&c.diagnostics(&view, 1));
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(diags[0].starts_with("missing-translation:") && diags[0].contains("ru"), "{diags:?}");
    c.shutdown();
}

#[test]
fn configuration_keys() {
    let root = fixture("vendored");
    let mut c = Client::start();
    c.initialize(&root);

    let view = root.join("views/site/index.php");
    let text = c.open(&view);
    let l = complete_at(&mut c, &view, &text, "'type' => 'warning'", 1);
    assert!(l.contains(&"type".to_string()) && l.contains(&"id".to_string()), "{l:?}");
    assert!(!l.contains(&"counter".to_string()), "static property offered: {l:?}");
    let md = hover_at(&mut c, &view, &text, "'type' =>", 2);
    assert!(md.contains("One of info"), "{md}");
    let d = definition_at(&mut c, &view, &text, "'type' =>", 2);
    assert!(d.iter().any(|u| u.ends_with("widgets/Alert.php")), "{d:?}");
    let diags = codes(&c.diagnostics(&view, 1));
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(diags[0].starts_with("unknown-property:") && diags[0].contains("typo"), "{diags:?}");

    let cfg = root.join("config/web.php");
    let text = c.open(&cfg);
    let l = complete_at(&mut c, &cfg, &text, "'ttl' => 60", 1);
    assert!(l.contains(&"ttl".to_string()) && l.contains(&"prefix".to_string()), "{l:?}");
    let diags = codes(&c.diagnostics(&cfg, 1));
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(diags[0].contains("'tll'"), "{diags:?}");

    // Validator options in rules().
    let model = root.join("models/Profile.php");
    let text = c.open(&model);
    let l = complete_at(&mut c, &model, &text, "'max' => 32", 1);
    for k in ["max", "min", "message", "skipOnEmpty"] {
        assert!(l.contains(&k.to_string()), "{k} missing: {l:?}");
    }
    let md = hover_at(&mut c, &model, &text, "'max' => 32", 2);
    assert!(md.contains("Maximum length"), "{md}");
    c.shutdown();
}

#[test]
fn rbac_and_assets() {
    let root = fixture("basic");
    let mut c = Client::start();
    c.initialize(&root);

    let ctl = root.join("controllers/SiteController.php");
    let text = c.open(&ctl);
    let l = complete_at(&mut c, &ctl, &text, "can('updatePost')", "can('".len());
    assert!(l.contains(&"admin".to_string()) && l.contains(&"updatePost".to_string()), "{l:?}");
    let l = complete_at(&mut c, &ctl, &text, "'roles' => ['@', 'admin']", "'roles' => ['@', '".len());
    assert!(l.contains(&"?".to_string()) && l.contains(&"admin".to_string()), "{l:?}");
    let d = definition_at(&mut c, &ctl, &text, "can('updatePost')", "can('up".len());
    assert!(d.iter().any(|u| u.contains("m240103_000000_init_rbac")), "{d:?}");

    let asset = root.join("assets/AppAsset.php");
    let text = c.open(&asset);
    let l = complete_at(&mut c, &asset, &text, "'css/site.css'", "'css/".len());
    assert!(l.contains(&"site.css".to_string()), "{l:?}");
    let links = c.request("textDocument/documentLink", json!({"textDocument": {"uri": uri(&asset)}}));
    let targets: Vec<&str> = links.as_array().unwrap().iter().map(|l| l["target"].as_str().unwrap()).collect();
    assert!(targets.iter().any(|t| t.contains("web/css/site.css")), "{targets:?}");
    let diags = codes(&c.diagnostics(&asset, 1));
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(diags[0].starts_with("asset-not-found:") && diags[0].contains("missing.css"), "{diags:?}");
    let l = complete_at(&mut c, &asset, &text, "'yii\\web\\YiiAsset'", 1);
    assert!(l.contains(&"app\\assets\\AppAsset".to_string()), "{l:?}");
    c.shutdown();
}

#[test]
fn class_strings_and_missing_includes() {
    let root = temp_copy("basic");
    let cfg = root.join("config/console.php");
    let text = std::fs::read_to_string(&cfg).unwrap().replace(
        "$db = require __DIR__ . '/db.php';",
        "$db = require __DIR__ . '/db.php';\n$local = require __DIR__ . '/console-local.php';\n$gone = require __DIR__ . '/gone.php';\nif (file_exists(__DIR__ . '/opt.php')) { require __DIR__ . '/opt.php'; }",
    );
    let text =
        text.replace("'db' => $db,", "'db' => $db,\n        'mutex' => ['class' => 'app\\components\\Settings'],");
    std::fs::write(&cfg, &text).unwrap();

    let mut c = Client::start();
    c.initialize(&root);
    let text = c.open(&cfg);
    let mut diags = codes(&c.diagnostics(&cfg, 3));
    diags.sort();
    assert_eq!(diags.len(), 3, "{diags:?}");
    let has = |code: &str, text: &str| diags.iter().any(|d| d.starts_with(code) && d.contains(text));
    assert!(has("missing-config-file:", "console-local.php") && has("missing-config-file:", "php init"), "{diags:?}");
    assert!(has("missing-config-file:", "gone.php"), "{diags:?}");
    assert!(has("unknown-class:", "Queue"), "{diags:?}");

    let md = hover_at(&mut c, &cfg, &text, "'app\\components\\Settings'", 3);
    assert!(md.contains("app\\components\\Settings"), "{md}");
    let d = definition_at(&mut c, &cfg, &text, "'app\\components\\Settings'", 3);
    assert!(d.iter().any(|u| u.ends_with("components/Settings.php")), "{d:?}");
    let l = complete_at(&mut c, &cfg, &text, "'app\\components\\Settings'", "'app\\comp".len());
    assert!(l.contains(&"app\\components\\Settings".to_string()), "{l:?}");
    c.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn conditional_view_path_lists_every_candidate() {
    let root = fixture("viewpaths");
    let mut c = Client::start();
    c.initialize(&root);
    let ctl = root.join("controllers/SalesController.php");
    let text = c.open(&ctl);
    // Wait for the project model.
    let l = complete_at(&mut c, &ctl, &text, "render('index')", "render('".len());
    assert!(l.contains(&"only-new".to_string()), "{l:?}");
    // Two locations: the editor shows a list to pick from.
    let mut d = definition_at(&mut c, &ctl, &text, "render('index')", "render('in".len());
    d.sort();
    assert_eq!(d.len(), 2, "{d:?}");
    assert!(d[0].ends_with("views/sales/index.php"), "{d:?}");
    assert!(d[1].ends_with("views/sales/redesign/index.php"), "{d:?}");
    let d = definition_at(&mut c, &ctl, &text, "render($view", "render($v".len());
    assert_eq!(d.len(), 2, "{d:?}");
    let diags = codes(&c.diagnostics(&ctl, 2));
    assert_eq!(diags.iter().filter(|d| d.starts_with("view-not-found:")).count(), 2, "{diags:?}");
    c.shutdown();
}

#[test]
fn view_this_context_and_parameters() {
    let root = fixture("viewctx");
    let mut c = Client::start();
    c.initialize(&root);
    let view = root.join("views/site/index.php");
    let text = c.open(&view);
    let l = complete_at(&mut c, &view, &text, "$this->context->menu", "$this->context->".len());
    assert!(l.contains(&"menu".to_string()) && l.contains(&"enableCsrfValidation".to_string()), "{l:?}");
    let md = hover_at(&mut c, &view, &text, "$this->title", 1);
    assert!(md.contains("\\app\\components\\View"), "{md}");
    let md = hover_at(&mut c, &view, &text, "$post->title", 1);
    assert!(md.contains("\\app\\models\\Post"), "{md}");

    let ctl = root.join("controllers/SiteController.php");
    let text = c.open(&ctl);
    let l = complete_at(&mut c, &ctl, &text, "['title' => 'Missing']", "['".len());
    assert!(l.contains(&"post".to_string()) && l.contains(&"hint".to_string()), "{l:?}");
    let diags = codes(&c.diagnostics(&ctl, 2));
    assert!(diags.iter().any(|d| d.starts_with("view-missing-param:") && d.contains("$post")), "{diags:?}");
    assert!(diags.iter().any(|d| d.starts_with("view-unused-param:") && d.contains("$extra")), "{diags:?}");
    c.shutdown();
}

#[test]
fn moving_a_view_updates_render_names() {
    let root = fixture("moves");
    let mut c = Client::start();
    let init = c.initialize(&root);
    let ops = &init["capabilities"]["workspace"]["fileOperations"];
    assert!(ops["willRename"]["filters"].as_array().is_some_and(|f| f.len() == 2), "{ops}");
    assert!(ops["didRename"].is_object(), "{ops}");

    // An open buffer with unsaved text is read instead of the file on disk.
    let ctl = root.join("controllers/SiteController.php");
    let text = std::fs::read_to_string(&ctl).unwrap().replace("renderPartial('_item'", "renderPartial( '_item'");
    c.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri(&ctl), "languageId": "php", "version": 1, "text": text}}),
    );
    let params = json!({"files": [{
        "oldUri": uri(&root.join("views/site/_item.php")),
        "newUri": uri(&root.join("views/site/_row.php")),
    }]});
    let edit = c.request_until("workspace/willRenameFiles", params);
    let changes = &edit["changes"];
    let ctl_edits = changes[uri(&ctl)].as_array().expect("controller edits");
    assert_eq!(ctl_edits.len(), 1, "{edit}");
    assert_eq!(ctl_edits[0]["newText"], "_row");
    let line = ctl_edits[0]["range"]["start"]["line"].as_u64().unwrap() as usize;
    let col = ctl_edits[0]["range"]["start"]["character"].as_u64().unwrap() as usize;
    assert_eq!(&text.lines().nth(line).unwrap()[col..col + 5], "_item", "{edit}");
    let index = root.join("views/site/index.php");
    assert_eq!(changes[uri(&index)][0]["newText"], "_row", "{edit}");

    // A file that no view name points to: no edit.
    let params = json!({"files": [{
        "oldUri": uri(&root.join("config/web.php")),
        "newUri": uri(&root.join("config/main.php")),
    }]});
    assert!(c.request("workspace/willRenameFiles", params).is_null());
    c.notify("workspace/didRenameFiles", json!({"files": []}));
    c.shutdown();
}

#[test]
fn active_query_types_on_hover() {
    let root = fixture("types");
    let mut c = Client::start();
    c.initialize(&root);
    let ctl = root.join("controllers/PostController.php");
    let text = c.open(&ctl);
    let pos = position_of(&text, "->recent()->one()", "->recent()->o".len());
    let h = c.request_until("textDocument/hover", json!({"textDocument": {"uri": uri(&ctl)}, "position": pos}));
    let md = h["contents"]["value"].as_str().unwrap_or_default();
    assert!(md.contains("`\\app\\models\\Post|null`"), "{h}");
    c.shutdown();
}

/// Line and UTF-16 column, as Zed counts them.
fn position16(text: &str, needle: &str, extra: usize) -> Value {
    let off = text.rfind(needle).unwrap_or_else(|| panic!("{needle} not found")) + extra;
    let line = text[..off].matches('\n').count();
    let start = text[..off].rfind('\n').map_or(0, |i| i + 1);
    json!({"line": line, "character": text[start..off].encode_utf16().count()})
}

#[test]
fn cyrillic_views_with_utf16_positions() {
    let root = fixture("viewctx");
    let mut c = Client::start();
    let init = c.initialize_with(&root, json!(["utf-16"]));
    assert_ne!(init["capabilities"]["positionEncoding"], "utf-8", "{init}");
    let view = root.join("views/site/index.php");
    let src = std::fs::read_to_string(&view).unwrap();
    let text = format!(
        "<?php /* Главная страница: «Привет» 😀 */ ?>\n{src}\n<h1>Заголовок</h1>\n\
         <?php $t = 'ўзбек'; /* а) б->в */ echo $this->title, $this->context->menu; ?>\n"
    );
    c.open_text(&view, &text);
    let complete = |c: &mut Client, needle: &str, extra: usize| {
        let pos = position16(&text, needle, extra);
        labels(
            &c.request_until("textDocument/completion", json!({"textDocument": {"uri": uri(&view)}, "position": pos})),
        )
    };
    let l = complete(&mut c, "$this->context->menu", "$this->context->".len());
    assert!(l.contains(&"menu".to_string()), "{l:?}");
    let l = complete(&mut c, "$this->title, ", "$this->".len());
    assert!(!l.is_empty(), "nothing after $this->");
    // Right after a Cyrillic letter, where the server used to crash.
    let pos = position16(&text, "а) б", "а".len());
    let r = c.request_raw("textDocument/completion", json!({"textDocument": {"uri": uri(&view)}, "position": pos}));
    assert!(r.get("error").is_none(), "{r}");
    let pos = position16(&text, "$this->title, ", "$this->t".len());
    let r = c.request("textDocument/hover", json!({"textDocument": {"uri": uri(&view)}, "position": pos}));
    let range = &r["range"];
    assert_eq!(range["start"], position16(&text, "$this->title, ", "$this->".len()), "{r}");
    assert_eq!(range["end"], position16(&text, "$this->title, ", "$this->title".len()), "{r}");

    // A request the server can't read gets an error, and the server goes on.
    let r = c.request_raw("textDocument/completion", json!({"textDocument": 42}));
    assert!(r.get("error").is_some(), "{r}");
    let l = complete(&mut c, "$this->context->menu", "$this->context->".len());
    assert!(l.contains(&"menu".to_string()), "{l:?}");
    c.shutdown();
}
