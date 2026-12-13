//! The LSP loop over stdio.

use crate::engine::{self, Action, ActionKind, Change, Ctx, ItemKind, Target};
use crate::feat;
use crate::project::Workspace;
use crate::settings::{Settings, Severity};
use crate::text::{offset_at, Encoding, Span};
use crate::uri;
use crate::version;
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidChangeWatchedFiles, DidCloseTextDocument, DidOpenTextDocument, DidRenameFiles,
    DidSaveTextDocument, Notification as _, PublishDiagnostics, ShowMessage,
};
use lsp_types::request::{
    CodeActionRequest, Completion, DocumentLinkRequest, ExecuteCommand, GotoDefinition, HoverRequest, Request as _,
    WillRenameFiles, WorkspaceSymbolRequest,
};
use lsp_types::*;
use std::collections::{HashMap, HashSet};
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

/// Runs `f` and turns a panic into an error message, so that a bug hit by
/// one request or file doesn't stop the whole server.
fn guard<R>(what: &str, f: impl FnOnce() -> R) -> Result<R, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|e| {
        let msg = e
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| e.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into());
        log(0, format!("{what} failed: {msg}"));
        msg
    })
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
    /// The client applies `CreateFile` operations in workspace edits.
    can_create_files: bool,
    /// URIs we published diagnostics for (to clear them later).
    published: HashSet<String>,
    building: bool,
    rebuild_queued: bool,
    model_tx: Sender<Option<Arc<Workspace>>>,
    model_rx: Receiver<Option<Arc<Workspace>>>,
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

    let can_create_files = caps
        .workspace
        .as_ref()
        .and_then(|w| w.workspace_edit.as_ref())
        .map(|e| {
            e.document_changes.unwrap_or(false)
                && e.resource_operations.as_ref().map(|r| r.contains(&ResourceOperationKind::Create)).unwrap_or(false)
        })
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
        can_create_files,
        published: HashSet::new(),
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
        caps.document_link_provider =
            Some(DocumentLinkOptions { resolve_provider: Some(false), work_done_progress_options: Default::default() });
        caps.code_action_provider = Some(CodeActionProviderCapability::Options(code_action_options()));
        caps.execute_command_provider = Some(command_options());
        caps.workspace_symbol_provider = Some(OneOf::Left(true));
        // Moving a view file updates the `render()` names that point to it.
        let renames = FileOperationRegistrationOptions {
            filters: vec![
                FileOperationFilter {
                    scheme: Some("file".into()),
                    pattern: FileOperationPattern {
                        glob: "**/*.php".into(),
                        matches: Some(FileOperationPatternKind::File),
                        options: None,
                    },
                },
                FileOperationFilter {
                    scheme: Some("file".into()),
                    pattern: FileOperationPattern {
                        glob: "**".into(),
                        matches: Some(FileOperationPatternKind::Folder),
                        options: None,
                    },
                },
            ],
        };
        caps.workspace = Some(WorkspaceServerCapabilities {
            workspace_folders: None,
            file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(renames.clone()),
                did_rename: Some(renames),
                ..Default::default()
            }),
        });
    }
    caps
}

fn completion_options() -> CompletionOptions {
    CompletionOptions {
        trigger_characters: Some([">", "'", "\"", "@", "/", ":", "."].iter().map(|s| s.to_string()).collect()),
        resolve_provider: Some(false),
        ..Default::default()
    }
}

fn code_action_options() -> CodeActionOptions {
    CodeActionOptions {
        code_action_kinds: Some(vec![CodeActionKind::QUICKFIX, CodeActionKind::REFACTOR]),
        resolve_provider: Some(false),
        work_done_progress_options: Default::default(),
    }
}

fn command_options() -> ExecuteCommandOptions {
    ExecuteCommandOptions {
        commands: engine::COMMANDS.iter().map(|c| c.to_string()).collect(),
        work_done_progress_options: Default::default(),
    }
}

fn item_kind(k: ItemKind) -> CompletionItemKind {
    match k {
        ItemKind::Property => CompletionItemKind::PROPERTY,
        ItemKind::Field => CompletionItemKind::FIELD,
        ItemKind::Method => CompletionItemKind::METHOD,
        ItemKind::File => CompletionItemKind::FILE,
        ItemKind::Folder => CompletionItemKind::FOLDER,
        ItemKind::Class => CompletionItemKind::CLASS,
        ItemKind::Value => CompletionItemKind::VALUE,
        ItemKind::Keyword => CompletionItemKind::KEYWORD,
        ItemKind::Constant => CompletionItemKind::CONSTANT,
        ItemKind::Module => CompletionItemKind::MODULE,
        ItemKind::Event => CompletionItemKind::EVENT,
        ItemKind::Reference => CompletionItemKind::REFERENCE,
        ItemKind::Text => CompletionItemKind::TEXT,
        ItemKind::Variable => CompletionItemKind::VARIABLE,
    }
}

fn lsp_severity(s: Severity) -> DiagnosticSeverity {
    match s {
        Severity::Error => DiagnosticSeverity::ERROR,
        Severity::Warning => DiagnosticSeverity::WARNING,
        Severity::Info => DiagnosticSeverity::INFORMATION,
        Severity::Hint => DiagnosticSeverity::HINT,
    }
}

fn zero_range() -> Range {
    Range::new(Position::new(0, 0), Position::new(0, 0))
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
                            let (id, method) = (req.id.clone(), req.method.clone());
                            match guard(&method, || self.on_request(req)) {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    log(0, format!("{method}: {e}"));
                                    self.send(Message::Response(Response::new_err(
                                        id,
                                        ErrorCode::InvalidParams as i32,
                                        e.to_string(),
                                    )));
                                }
                                Err(panic) => self.send(Message::Response(Response::new_err(
                                    id,
                                    ErrorCode::InternalError as i32,
                                    format!("yii2-lsp internal error: {panic}"),
                                ))),
                            }
                        }
                        Message::Notification(n) => {
                            let method = n.method.clone();
                            if let Ok(Err(e)) = guard(&method, || self.on_notification(n)) {
                                log(0, format!("{method}: {e}"));
                            }
                        }
                        Message::Response(_) => {}
                    }
                }
                recv(model_rx) -> ws => {
                    match ws {
                        Ok(Some(ws)) => {
                            let _ = guard("project model update", || self.on_model(ws));
                        }
                        // The build failed: keep the previous model.
                        Ok(None) => {
                            self.building = false;
                            if self.rebuild_queued {
                                self.rebuild_queued = false;
                                self.start_build();
                            }
                        }
                        Err(_) => {}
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
            let Ok(ws) = guard("project model build", || Workspace::build(&folders, &settings)) else {
                let _ = tx.send(None);
                return;
            };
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
            let _ = tx.send(Some(Arc::new(ws)));
        });
    }

    fn on_model(&mut self, ws: Arc<Workspace>) {
        self.building = false;
        let has_yii2 = ws.has_yii2();
        let (written, errors) = feat::stubs::write_workspace(&ws, false);
        for p in written {
            log(2, format!("wrote {}", p.display()));
        }
        for e in errors {
            log(1, format!("could not write stubs: {e}"));
        }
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
        let open: Vec<String> = self.docs.keys().cloned().collect();
        for u in open {
            self.publish(&u);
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
                register_options: Some(selector.clone()),
            },
            Registration {
                id: "yii2-document-link".into(),
                method: DocumentLinkRequest::METHOD.into(),
                register_options: Some(selector.clone()),
            },
            Registration {
                id: "yii2-code-action".into(),
                method: CodeActionRequest::METHOD.into(),
                register_options: Some({
                    let mut o = serde_json::to_value(code_action_options()).unwrap();
                    o["documentSelector"] = selector["documentSelector"].clone();
                    o
                }),
            },
            Registration {
                id: "yii2-execute-command".into(),
                method: ExecuteCommand::METHOD.into(),
                register_options: serde_json::to_value(command_options()).ok(),
            },
            Registration {
                id: "yii2-workspace-symbol".into(),
                method: WorkspaceSymbolRequest::METHOD.into(),
                register_options: None,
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
                let key = p.text_document.uri.as_str().to_string();
                self.docs.insert(key.clone(), p.text_document.text);
                self.publish(&key);
            }
            DidChangeTextDocument::METHOD => {
                let p: DidChangeTextDocumentParams = serde_json::from_value(n.params)?;
                if let Some(change) = p.content_changes.into_iter().last() {
                    // Full sync: the last change holds the whole document.
                    let key = p.text_document.uri.as_str().to_string();
                    self.update_index(&p.text_document.uri, &change.text);
                    self.docs.insert(key.clone(), change.text);
                    self.publish(&key);
                }
            }
            DidCloseTextDocument::METHOD => {
                let p: DidCloseTextDocumentParams = serde_json::from_value(n.params)?;
                self.docs.remove(p.text_document.uri.as_str());
                if self.published.remove(p.text_document.uri.as_str()) {
                    self.send_diagnostics(p.text_document.uri.clone(), vec![]);
                }
            }
            DidSaveTextDocument::METHOD => {
                let p: DidSaveTextDocumentParams = serde_json::from_value(n.params)?;
                if let Some(path) = uri::to_path(&p.text_document.uri) {
                    if let Some(text) = self.doc_text(&p.text_document.uri) {
                        self.update_index(&p.text_document.uri, &text);
                    }
                    if self.affects_model(&path) {
                        self.start_build();
                    }
                }
            }
            DidRenameFiles::METHOD => {
                // The edits were made in `willRenameFiles`; read the files
                // at their new places and the project again.
                let p: RenameFilesParams = serde_json::from_value(n.params)?;
                for f in &p.files {
                    let Ok(new_uri) = f.new_uri.parse::<Uri>() else { continue };
                    if let Some(text) = uri::to_path(&new_uri).and_then(|p| std::fs::read_to_string(p).ok()) {
                        self.update_index(&new_uri, &text);
                    }
                }
                if self.model.is_some() {
                    self.start_build();
                }
            }
            DidChangeWatchedFiles::METHOD => {
                let p: DidChangeWatchedFilesParams = serde_json::from_value(n.params)?;
                for c in &p.changes {
                    if c.typ != FileChangeType::DELETED && !self.docs.contains_key(c.uri.as_str()) {
                        if let Some(text) = uri::to_path(&c.uri).and_then(|p| std::fs::read_to_string(p).ok()) {
                            self.update_index(&c.uri, &text);
                        }
                    }
                }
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
            DocumentLinkRequest::METHOD => {
                let p: DocumentLinkParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.document_links(&p.text_document.uri))?
            }
            CodeActionRequest::METHOD => {
                let p: CodeActionParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.code_actions(&p))?
            }
            ExecuteCommand::METHOD => {
                let p: ExecuteCommandParams = serde_json::from_value(req.params)?;
                self.execute_command(&p)
            }
            WillRenameFiles::METHOD => {
                let p: RenameFilesParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.rename_edits(&p))?
            }
            WorkspaceSymbolRequest::METHOD => {
                let p: WorkspaceSymbolParams = serde_json::from_value(req.params)?;
                serde_json::to_value(self.workspace_symbols(&p.query))?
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

    fn update_index(&self, uri: &Uri, text: &str) {
        let (Some(model), Some(path)) = (self.model.as_ref(), uri::to_path(uri)) else { return };
        if !path.extension().map(|e| e == "php").unwrap_or(false) {
            return;
        }
        let path = crate::eval::normalize(&path);
        if let Some(root) = model.nearest_root(&path) {
            let rel = path.strip_prefix(&root.path).unwrap_or(&path);
            if root.versions.yii2 && !crate::eval::is_vendor_path(rel) {
                root.index.update_file(&path, text);
            }
        }
    }

    /// Runs `f` with the feature context of a document, or returns `None`
    /// when the file is not Yii 2 code.
    fn with_ctx<R>(&self, doc: &Uri, f: impl FnOnce(&Ctx) -> R) -> Option<R> {
        let model = self.model.as_ref()?;
        let path = uri::to_path(doc)?;
        let text = self.doc_text(doc)?;
        let fc = model.context_for(&path, &text);
        if !fc.version.allows_yii2() {
            log(3, format!("{}: silent ({:?}: {})", path.display(), fc.version, fc.reason));
            return None;
        }
        let tree = crate::php::parse(&text)?;
        let ctx = Ctx::new(model, &fc, &path, &text, &tree)?;
        Some(f(&ctx))
    }

    fn offset(&self, ctx: &Ctx, pos: Position) -> Option<usize> {
        offset_at(ctx.src, pos, self.encoding)
    }

    fn completion(&self, pos: &TextDocumentPositionParams) -> Option<CompletionResponse> {
        let enc = self.encoding;
        let items = self.with_ctx(&pos.text_document.uri, |ctx| {
            let off = self.offset(ctx, pos.position)?;
            Some(feat::complete(ctx, off))
        })??;
        if items.is_empty() {
            return None;
        }
        let items = items
            .into_iter()
            .map(|c| CompletionItem {
                label: c.label.clone(),
                kind: Some(item_kind(c.kind)),
                detail: c.detail,
                documentation: c
                    .doc
                    .map(|d| Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value: d })),
                sort_text: c.sort,
                filter_text: Some(c.label.clone()),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: c.span.to_lsp(enc),
                    new_text: c.insert.unwrap_or(c.label),
                })),
                ..Default::default()
            })
            .collect();
        Some(CompletionResponse::List(CompletionList { is_incomplete: false, items }))
    }

    fn hover(&self, pos: &TextDocumentPositionParams) -> Option<Hover> {
        let enc = self.encoding;
        let (md, span) = self.with_ctx(&pos.text_document.uri, |ctx| {
            let off = self.offset(ctx, pos.position)?;
            feat::hover(ctx, off)
        })??;
        Some(Hover {
            contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value: md }),
            range: Some(span.to_lsp(enc)),
        })
    }

    fn location(&self, t: &Target) -> Option<Location> {
        Some(Location {
            uri: uri::from_path(&t.path)?,
            range: t.span.map(|s: Span| s.to_lsp(self.encoding)).unwrap_or_else(zero_range),
        })
    }

    fn definition(&self, pos: &TextDocumentPositionParams) -> Option<GotoDefinitionResponse> {
        let targets = self.with_ctx(&pos.text_document.uri, |ctx| {
            let off = self.offset(ctx, pos.position)?;
            Some(feat::definition(ctx, off))
        })??;
        let locs: Vec<Location> = targets.iter().filter_map(|t| self.location(t)).collect();
        if locs.is_empty() {
            None
        } else {
            Some(GotoDefinitionResponse::Array(locs))
        }
    }

    fn document_links(&self, doc: &Uri) -> Option<Vec<DocumentLink>> {
        let links = self.with_ctx(doc, feat::links)?;
        let enc = self.encoding;
        Some(
            links
                .into_iter()
                .filter_map(|l| {
                    let mut target = uri::from_path(&l.target.path)?;
                    if let Some(s) = l.target.span {
                        target = format!("{}#L{}", target.as_str(), s.start.line + 1).parse().ok()?;
                    }
                    Some(DocumentLink {
                        range: l.span.to_lsp(enc),
                        target: Some(target),
                        tooltip: Some(l.tooltip),
                        data: None,
                    })
                })
                .collect(),
        )
    }

    fn diagnostics_for(&self, key: &str) -> Option<(Uri, Vec<Diagnostic>)> {
        let doc: Uri = key.parse().ok()?;
        let enc = self.encoding;
        let diags = self.with_ctx(&doc, feat::diagnostics).unwrap_or_default();
        let diags = diags
            .into_iter()
            .map(|d| Diagnostic {
                range: d.span.to_lsp(enc),
                severity: Some(lsp_severity(d.severity)),
                code: Some(NumberOrString::String(d.code.to_string())),
                source: Some("yii2".into()),
                message: d.message,
                ..Default::default()
            })
            .collect();
        Some((doc, diags))
    }

    fn publish(&mut self, key: &str) {
        if self.model.is_none() {
            return;
        }
        let Some((doc, diags)) = self.diagnostics_for(key) else { return };
        if diags.is_empty() && !self.published.contains(key) {
            return;
        }
        if diags.is_empty() {
            self.published.remove(key);
        } else {
            self.published.insert(key.to_string());
        }
        self.send_diagnostics(doc, diags);
    }

    fn send_diagnostics(&self, doc: Uri, diagnostics: Vec<Diagnostic>) {
        let params = PublishDiagnosticsParams { uri: doc, diagnostics, version: None };
        self.send(Message::Notification(Notification::new(PublishDiagnostics::METHOD.into(), params)));
    }

    fn workspace_edit(&self, changes: &[Change]) -> Option<WorkspaceEdit> {
        let enc = self.encoding;
        let mut ops = vec![];
        for c in changes {
            match c {
                Change::Create { path, content } => {
                    if !self.can_create_files {
                        return None;
                    }
                    let u = uri::from_path(path)?;
                    ops.push(DocumentChangeOperation::Op(ResourceOp::Create(CreateFile {
                        uri: u.clone(),
                        options: Some(CreateFileOptions { overwrite: Some(false), ignore_if_exists: Some(true) }),
                        annotation_id: None,
                    })));
                    ops.push(DocumentChangeOperation::Edit(TextDocumentEdit {
                        text_document: OptionalVersionedTextDocumentIdentifier { uri: u, version: None },
                        edits: vec![OneOf::Left(TextEdit { range: zero_range(), new_text: content.clone() })],
                    }));
                }
                Change::Insert { path, at, text } | Change::Replace { path, at, text } => {
                    let u = uri::from_path(path)?;
                    ops.push(DocumentChangeOperation::Edit(TextDocumentEdit {
                        text_document: OptionalVersionedTextDocumentIdentifier { uri: u, version: None },
                        edits: vec![OneOf::Left(TextEdit { range: at.to_lsp(enc), new_text: text.clone() })],
                    }));
                }
            }
        }
        if !self.can_create_files {
            // Plain `changes` map for clients without document changes.
            #[allow(clippy::mutable_key_type)] // the LSP type is keyed by Uri
            let mut map: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
            for op in ops {
                if let DocumentChangeOperation::Edit(e) = op {
                    for edit in e.edits {
                        if let OneOf::Left(t) = edit {
                            map.entry(e.text_document.uri.clone()).or_default().push(t);
                        }
                    }
                }
            }
            return Some(WorkspaceEdit { changes: Some(map), ..Default::default() });
        }
        Some(WorkspaceEdit { document_changes: Some(DocumentChanges::Operations(ops)), ..Default::default() })
    }

    /// `workspace/willRenameFiles`: new names for the views that move.
    fn rename_edits(&self, p: &RenameFilesParams) -> Option<WorkspaceEdit> {
        let model = self.model.as_ref()?;
        let moves: Vec<feat::moves::Move> = p
            .files
            .iter()
            .filter_map(|f| {
                let from = uri::to_path(&f.old_uri.parse().ok()?)?;
                let to = uri::to_path(&f.new_uri.parse().ok()?)?;
                Some(feat::moves::Move::new(&from, &to))
            })
            .collect();
        let read = |path: &Path| -> Option<String> {
            let u = uri::from_path(path)?;
            self.doc_text(&u)
        };
        let started = std::time::Instant::now();
        let files = feat::moves::workspace_edits(model, &moves, &read);
        log(3, format!("willRenameFiles: {} file(s) to edit in {} ms", files.len(), started.elapsed().as_millis()));
        if files.is_empty() {
            return None;
        }
        #[allow(clippy::mutable_key_type)] // the LSP type is keyed by Uri
        let mut map: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        for (path, edits) in files {
            let Some(u) = uri::from_path(&path) else { continue };
            map.insert(
                u,
                edits
                    .into_iter()
                    .map(|(span, text)| TextEdit { range: span.to_lsp(self.encoding), new_text: text })
                    .collect(),
            );
        }
        Some(WorkspaceEdit { changes: Some(map), ..Default::default() })
    }

    fn code_actions(&self, p: &CodeActionParams) -> Option<CodeActionResponse> {
        let actions: Vec<Action> = self.with_ctx(&p.text_document.uri, |ctx| {
            let start = offset_at(ctx.src, p.range.start, self.encoding)?;
            let end = offset_at(ctx.src, p.range.end, self.encoding)?;
            Some(feat::actions(ctx, start, end))
        })??;
        let only = p.context.only.clone();
        let mut out = vec![];
        for a in actions {
            let kind = match a.kind {
                ActionKind::QuickFix => CodeActionKind::QUICKFIX,
                ActionKind::Refactor => CodeActionKind::REFACTOR,
            };
            if let Some(only) = &only {
                if !only.iter().any(|o| kind.as_str().starts_with(o.as_str())) {
                    continue;
                }
            }
            let edit = if a.changes.is_empty() {
                None
            } else {
                match self.workspace_edit(&a.changes) {
                    Some(e) => Some(e),
                    None => continue,
                }
            };
            let diagnostics = a.fixes.map(|code| {
                p.context
                    .diagnostics
                    .iter()
                    .filter(|d| d.code == Some(NumberOrString::String(code.to_string())))
                    .cloned()
                    .collect::<Vec<_>>()
            });
            out.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: a.title.clone(),
                kind: Some(kind),
                diagnostics: diagnostics.filter(|d| !d.is_empty()),
                edit,
                command: a.command.map(|(cmd, args)| Command { title: a.title, command: cmd, arguments: Some(args) }),
                ..Default::default()
            }));
        }
        Some(out)
    }

    fn show_message(&self, typ: MessageType, message: String) {
        let params = ShowMessageParams { typ, message };
        self.send(Message::Notification(Notification::new(ShowMessage::METHOD.into(), params)));
    }

    fn execute_command(&mut self, p: &ExecuteCommandParams) -> serde_json::Value {
        match p.command.as_str() {
            engine::CMD_GENERATE_STUBS => {
                let Some(model) = self.model.clone() else { return serde_json::Value::Null };
                let (_, errors) = feat::stubs::write_workspace(&model, true);
                for e in errors {
                    self.show_message(MessageType::ERROR, format!("Yii 2 stubs: {e}"));
                }
                let written: Vec<String> = model
                    .roots
                    .iter()
                    .filter(|r| r.enabled && r.versions.yii2)
                    .map(|r| r.stub_dir.join(feat::stubs::FILE))
                    .filter(|p| p.is_file())
                    .map(|p| p.display().to_string())
                    .collect();
                if !written.is_empty() {
                    self.show_message(MessageType::INFO, format!("Yii 2 IDE helper: {}", written.join(", ")));
                }
                serde_json::json!(written)
            }
            engine::CMD_RELOAD => {
                self.start_build();
                serde_json::Value::Null
            }
            engine::CMD_FILE_CONTEXT => {
                let Some(model) = self.model.clone() else { return serde_json::Value::Null };
                let Some(doc) = p.arguments.first().and_then(|a| a.as_str()).and_then(|s| s.parse::<Uri>().ok()) else {
                    return serde_json::Value::Null;
                };
                let Some(path) = uri::to_path(&doc) else { return serde_json::Value::Null };
                let text = self.doc_text(&doc).unwrap_or_default();
                let fc = model.context_for(&path, &text);
                let apps: Vec<&str> = fc.apps.iter().map(|a| a.name.as_str()).collect();
                let msg = format!("{:?}: {} (applications: {})", fc.version, fc.reason, apps.join(", "));
                self.show_message(MessageType::INFO, msg.clone());
                serde_json::Value::String(msg)
            }
            _ => serde_json::Value::Null,
        }
    }

    #[allow(deprecated)]
    fn workspace_symbols(&self, query: &str) -> Option<Vec<SymbolInformation>> {
        let model = self.model.as_ref()?;
        let mut out = vec![];
        for s in feat::symbols(model, query) {
            let Some(location) = self.location(&s.target) else { continue };
            out.push(SymbolInformation {
                name: s.name,
                kind: s.kind,
                tags: None,
                deprecated: None,
                location,
                container_name: Some(s.container),
            });
        }
        Some(out)
    }
}
