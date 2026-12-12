//! The LSP loop over stdio.

use crate::features;
use crate::project::Workspace;
use crate::settings::Settings;
use crate::text::{offset_at, Encoding};
use crate::uri;
use crate::version;
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidChangeWatchedFiles, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Notification as _,
};
use lsp_types::request::{Completion, GotoDefinition, HoverRequest, Request as _};
use lsp_types::*;
use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

static LOG_LEVEL: AtomicU8 = AtomicU8::new(2);

/// 0 = error, 1 = warn, 2 = info, 3 = debug. Logs go to stderr, which Zed
/// shows in its language server log view.
pub fn log(level: u8, msg: impl AsRef<str>) {
    if level <= LOG_LEVEL.load(Ordering::Relaxed) {
        let tag = ["ERROR", "WARN", "INFO", "DEBUG"][level.min(3) as usize];
        eprintln!("[yii2-lsp {tag}] {}", msg.as_ref());
    }
}

fn set_log_level(s: Option<&str>) {
    let lvl = match s.map(|s| s.to_ascii_lowercase()) {
        Some(ref s) if s == "error" => 0,
        Some(ref s) if s == "warn" => 1,
        Some(ref s) if s == "debug" => 3,
        _ => 2,
    };
    LOG_LEVEL.store(lvl, Ordering::Relaxed);
}

type BoxError = Box<dyn Error + Sync + Send>;

struct State {
    conn: Connection,
    encoding: Encoding,
    folders: Vec<PathBuf>,
    settings: Settings,
    docs: HashMap<String, String>,
    model: Option<Arc<Workspace>>,
    /// Feature capabilities announced (statically or by registration).
    features_on: bool,
    can_register_features: bool,
    can_watch_files: bool,
    building: bool,
    rebuild_queued: bool,
    model_tx: Sender<Arc<Workspace>>,
    model_rx: Receiver<Arc<Workspace>>,
    next_request: i32,
}

pub fn run_stdio() -> Result<(), BoxError> {
    let (conn, io_threads) = Connection::stdio();
    let (id, params) = conn.initialize_start()?;
    let init: InitializeParams = serde_json::from_value(params)?;

    let settings = match &init.initialization_options {
        Some(v) if !v.is_null() => Settings::from_json(v).unwrap_or_else(|e| {
            log(0, format!("invalid initialization options: {e}"));
            Settings::default()
        }),
        _ => Settings::default(),
    };
    set_log_level(settings.log_level.as_deref());

    let encoding = if init
        .capabilities
        .general
        .as_ref()
        .and_then(|g| g.position_encodings.as_ref())
        .map(|e| e.contains(&PositionEncodingKind::UTF8))
        .unwrap_or(false)
    {
        Encoding::Utf8
    } else {
        Encoding::Utf16
    };

    let mut folders: Vec<PathBuf> =
        init.workspace_folders.iter().flatten().filter_map(|f| uri::to_path(&f.uri)).collect();
    #[allow(deprecated)]
    if folders.is_empty() {
        if let Some(p) = init.root_uri.as_ref().and_then(uri::to_path) {
            folders.push(p);
        }
    }

    // Cheap check so we can decide which capabilities to announce. The full
    // model is built in the background.
    let has_yii2 = settings.enabled != Some(false) && quick_has_yii2(&folders);
    log(
        2,
        format!(
            "starting {} for {:?}: Yii 2 {}",
            env!("CARGO_PKG_VERSION"),
            folders,
            if has_yii2 { "found" } else { "not found, staying silent" }
        ),
    );

    let caps = &init.capabilities;
    let can_register_features = caps
        .text_document
        .as_ref()
        .and_then(|t| t.completion.as_ref())
        .and_then(|c| c.dynamic_registration)
        .unwrap_or(false);
    let can_watch_files = caps
        .workspace
        .as_ref()
        .and_then(|w| w.did_change_watched_files.as_ref())
        .and_then(|d| d.dynamic_registration)
        .unwrap_or(false);

    let result = InitializeResult {
        capabilities: capabilities(has_yii2, encoding),
        server_info: Some(ServerInfo { name: "yii2-lsp".into(), version: Some(env!("CARGO_PKG_VERSION").into()) }),
    };
    conn.initialize_finish(id, serde_json::to_value(result)?)?;

    let (model_tx, model_rx) = unbounded();
    let mut state = State {
        conn,
        encoding,
        folders,
        settings,
        docs: HashMap::new(),
        model: None,
        features_on: has_yii2,
        can_register_features,
        can_watch_files,
        building: false,
        rebuild_queued: false,
        model_tx,
        model_rx,
        next_request: 1,
    };
    state.register_watchers();
    state.start_build();
    state.main_loop()?;
    drop(state);
    io_threads.join()?;
    log(2, "stopped");
    Ok(())
}

fn quick_has_yii2(folders: &[PathBuf]) -> bool {
    folders.iter().any(|f| {
        let mut dirs: Vec<PathBuf> = version::find_roots(f, 5).into_iter().collect();
        let mut cur = f.parent();
        for _ in 0..4 {
            let Some(d) = cur else { break };
            if d.join("composer.json").is_file() {
                dirs.push(d.to_path_buf());
                break;
            }
            cur = d.parent();
        }
        dirs.iter().any(|d| version::detect_root_versions(d).yii2)
    })
}

/// Only features we implement, and none that Zed sends to a single server
/// (rename, document symbols, highlights, formatting).
fn capabilities(features: bool, enc: Encoding) -> ServerCapabilities {
    let mut caps = ServerCapabilities {
        position_encoding: Some(match enc {
            Encoding::Utf8 => PositionEncodingKind::UTF8,
            Encoding::Utf16 => PositionEncodingKind::UTF16,
        }),
        text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
            open_close: Some(true),
            change: Some(TextDocumentSyncKind::FULL),
            save: Some(TextDocumentSyncSaveOptions::Supported(true)),
            ..Default::default()
        })),
        ..Default::default()
    };
    if features {
        caps.completion_provider = Some(completion_options());
        caps.hover_provider = Some(HoverProviderCapability::Simple(true));
        caps.definition_provider = Some(OneOf::Left(true));
    }
    caps
}

fn completion_options() -> CompletionOptions {
    CompletionOptions {
        trigger_characters: Some(vec![">".into()]),
        resolve_provider: Some(false),
        ..Default::default()
    }
}

impl State {
    fn main_loop(&mut self) -> Result<(), BoxError> {
        loop {
            let model_rx = self.model_rx.clone();
            select! {
                recv(self.conn.receiver) -> msg => {
                    let Ok(msg) = msg else { return Ok(()) };
                    match msg {
                        Message::Request(req) => {
                            if req.method == "shutdown" {
                                self.send(Message::Response(Response::new_ok(req.id, ())));
                                self.wait_for_exit();
                                return Ok(());
                            }
                            self.on_request(req)?;
                        }
                        Message::Notification(n) => self.on_notification(n)?,
                        Message::Response(_) => {}
                    }
                }
                recv(model_rx) -> ws => {
                    if let Ok(ws) = ws {
                        self.on_model(ws);
                    }
                }
            }
        }
    }

    /// After `shutdown`: wait for `exit`. Unlike `Connection::handle_shutdown`
    /// this tolerates late responses (e.g. to `client/registerCapability`).
    fn wait_for_exit(&self) {
        while let Ok(msg) = self.conn.receiver.recv_timeout(std::time::Duration::from_secs(30)) {
            match msg {
                Message::Notification(n) if n.method == "exit" => return,
                Message::Request(req) => self.send(Message::Response(Response::new_err(
                    req.id,
                    ErrorCode::InvalidRequest as i32,
                    "server is shutting down".into(),
                ))),
                _ => {}
            }
        }
    }

    fn send(&self, msg: Message) {
        if self.conn.sender.send(msg).is_err() {
            log(0, "client connection closed");
        }
    }

    fn request_to_client(&mut self, method: &str, params: serde_json::Value) {
        let id = RequestId::from(self.next_request);
        self.next_request += 1;
        self.send(Message::Request(Request::new(id, method.to_string(), params)));
    }

    fn register_watchers(&mut self) {
        if !self.can_watch_files {
            return;
        }
        let watchers = ["**/composer.json", "**/composer.lock", "**/.yii2-lsp.json", "**/*.php", "**/yii"]
            .iter()
            .map(|g| FileSystemWatcher { glob_pattern: GlobPattern::String(g.to_string()), kind: None })
            .collect();
        let reg = Registration {
            id: "yii2-lsp-watch".into(),
            method: DidChangeWatchedFiles::METHOD.into(),
            register_options: serde_json::to_value(DidChangeWatchedFilesRegistrationOptions { watchers }).ok(),
        };
        self.request_to_client(
            "client/registerCapability",
            serde_json::to_value(RegistrationParams { registrations: vec![reg] }).unwrap(),
        );
    }

    fn start_build(&mut self) {
        if self.building {
            self.rebuild_queued = true;
            return;
        }
        self.building = true;
        let folders = self.folders.clone();
        let settings = self.settings.clone();
        let tx = self.model_tx.clone();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let ws = Workspace::build(&folders, &settings);
            log(
                2,
                format!(
                    "project model built in {} ms: {} root(s), {} Yii 2 app(s)",
                    started.elapsed().as_millis(),
                    ws.roots.len(),
                    ws.roots.iter().map(|r| r.apps.len()).sum::<usize>()
                ),
            );
            for r in &ws.roots {
                log(3, format!("root {} versions {:?}", r.path.display(), r.versions.evidence));
                for a in &r.apps {
                    log(
                        3,
                        format!(
                            "  app {} ({:?}, {}) via {}: {} components",
                            a.name,
                            a.kind,
                            a.class,
                            a.discovered_by,
                            a.components.len()
                        ),
                    );
                }
            }
            for e in &ws.errors {
                log(1, e);
            }
            let _ = tx.send(Arc::new(ws));
        });
    }

    fn on_model(&mut self, ws: Arc<Workspace>) {
        self.building = false;
        let has_yii2 = ws.has_yii2();
        self.model = Some(ws);
        if has_yii2 && !self.features_on {
            if self.can_register_features {
                self.register_features();
                self.features_on = true;
            } else {
                log(1, "Yii 2 appeared in the workspace; restart the language server to enable features");
            }
        }
        if self.rebuild_queued {
            self.rebuild_queued = false;
            self.start_build();
        }
    }

    fn register_features(&mut self) {
        let selector = serde_json::json!({ "documentSelector": [{ "language": "php" }] });
        let mut completion = serde_json::to_value(completion_options()).unwrap();
        completion["documentSelector"] = selector["documentSelector"].clone();
        let regs = vec![
            Registration {
                id: "yii2-completion".into(),
                method: Completion::METHOD.into(),
                register_options: Some(completion),
            },
            Registration {
                id: "yii2-hover".into(),
                method: HoverRequest::METHOD.into(),
                register_options: Some(selector.clone()),
            },
            Registration {
                id: "yii2-definition".into(),
                method: GotoDefinition::METHOD.into(),
                register_options: Some(selector),
            },
        ];
        log(2, "Yii 2 found after start; registering features");
        self.request_to_client(
            "client/registerCapability",
            serde_json::to_value(RegistrationParams { registrations: regs }).unwrap(),
        );
    }

    fn on_notification(&mut self, n: Notification) -> Result<(), BoxError> {
        match n.method.as_str() {
            DidOpenTextDocument::METHOD => {
                let p: DidOpenTextDocumentParams = serde_json::from_value(n.params)?;
                self.docs.insert(p.text_document.uri.as_str().to_string(), p.text_document.text);
            }
            DidChangeTextDocument::METHOD => {
                let p: DidChangeTextDocumentParams = serde_json::from_value(n.params)?;
                if let Some(change) = p.content_changes.into_iter().last() {
                    // Full sync: the last change holds the whole document.
                    self.docs.insert(p.text_document.uri.as_str().to_string(), change.text);
                }
            }
            DidCloseTextDocument::METHOD => {
                let p: DidCloseTextDocumentParams = serde_json::from_value(n.params)?;
                self.docs.remove(p.text_document.uri.as_str());
            }
            DidSaveTextDocument::METHOD => {
                let p: DidSaveTextDocumentParams = serde_json::from_value(n.params)?;
                if let Some(path) = uri::to_path(&p.text_document.uri) {
                    if self.affects_model(&path) {
                        self.start_build();
                    }
                }
            }
            DidChangeWatchedFiles::METHOD => {
                let p: DidChangeWatchedFilesParams = serde_json::from_value(n.params)?;
                let relevant =
                    p.changes.iter().filter_map(|c| uri::to_path(&c.uri)).any(|path| self.affects_model(&path));
                if relevant {
                    self.start_build();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn affects_model(&self, path: &Path) -> bool {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if matches!(name.as_str(), "composer.json" | "composer.lock" | ".yii2-lsp.json") {
            return true;
        }
        let path = crate::eval::normalize(path);
        match &self.model {
            Some(m) => {
                m.dependencies.contains(&path)
                    || (name == "index.php" || name == "yii") && !crate::eval::is_vendor_path(&path)
            }
            None => false,
        }
    }

    fn doc_text(&self, uri: &Uri) -> Option<String> {
        if let Some(t) = self.docs.get(uri.as_str()) {
            return Some(t.clone());
        }
        std::fs::read_to_string(uri::to_path(uri)?).ok()
    }

    fn on_request(&mut self, req: Request) -> Result<(), BoxError> {
        let id = req.id.clone();
        let result = match req.method.as_str() {
            Completion::METHOD => {
                let p: CompletionParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.completion(&p.text_document_position))?
            }
            HoverRequest::METHOD => {
                let p: HoverParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.hover(&p.text_document_position_params))?
            }
            GotoDefinition::METHOD => {
                let p: GotoDefinitionParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.definition(&p.text_document_position_params))?
            }
            _ => {
                self.send(Message::Response(Response::new_err(
                    id,
                    ErrorCode::MethodNotFound as i32,
                    format!("unsupported method {}", req.method),
                )));
                return Ok(());
            }
        };
        self.send(Message::Response(Response::new_ok(id, result)));
        Ok(())
    }

    /// Text, parse tree, cursor offset and file context for a position, or
    /// `None` when the file is not Yii 2 code.
    fn prepare<R>(
        &self,
        pos: &TextDocumentPositionParams,
        f: impl FnOnce(&str, &tree_sitter::Tree, usize, &crate::project::FileContext) -> R,
    ) -> Option<R> {
        let model = self.model.as_ref()?;
        let path = uri::to_path(&pos.text_document.uri)?;
        let text = self.doc_text(&pos.text_document.uri)?;
        let ctx = model.context_for(&path, &text);
        if !ctx.version.allows_yii2() {
            log(3, format!("{}: silent ({:?}: {})", path.display(), ctx.version, ctx.reason));
            return None;
        }
        let offset = offset_at(&text, pos.position, self.encoding)?;
        let tree = features::parse(&text)?;
        Some(f(&text, &tree, offset, &ctx))
    }

    fn completion(&self, pos: &TextDocumentPositionParams) -> Option<CompletionResponse> {
        let enc = self.encoding;
        let items = self.prepare(pos, features::complete)?;
        if items.is_empty() {
            return None;
        }
        let items = items
            .into_iter()
            .map(|c| CompletionItem {
                label: c.id.clone(),
                kind: Some(CompletionItemKind::PROPERTY),
                detail: Some(c.detail),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: c.documentation,
                })),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range: c.span.to_lsp(enc), new_text: c.id })),
                ..Default::default()
            })
            .collect();
        Some(CompletionResponse::List(CompletionList { is_incomplete: false, items }))
    }

    fn hover(&self, pos: &TextDocumentPositionParams) -> Option<Hover> {
        let enc = self.encoding;
        let (md, span) = self.prepare(pos, features::hover)??;
        Some(Hover {
            contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value: md }),
            range: Some(span.to_lsp(enc)),
        })
    }

    fn definition(&self, pos: &TextDocumentPositionParams) -> Option<GotoDefinitionResponse> {
        let origins = self.prepare(pos, features::definition)?;
        let locs: Vec<Location> = origins.iter().filter_map(|o| features::location(o, self.encoding)).collect();
        if locs.is_empty() {
            None
        } else {
            Some(GotoDefinitionResponse::Array(locs))
        }
    }
}
