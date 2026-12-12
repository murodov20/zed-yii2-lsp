//! Shared context and result types for the editor features.
//!
//! Every feature looks at one place in the code and answers only when that
//! place is Yii specific (a view name in `render()`, a route, a config key,
//! ...). Anywhere else it returns nothing, so the main PHP server stays in
//! charge of ordinary PHP.

use crate::index::ClassIndex;
use crate::php::NameScope;
use crate::project::{App, FileContext, Root, Workspace};
use crate::settings::{Settings, Severity};
use crate::text::Span;
use std::path::{Path, PathBuf};
use tree_sitter::Tree;

/// Everything a feature needs to know about the file being edited.
pub struct Ctx<'a> {
    pub ws: &'a Workspace,
    pub root: &'a Root,
    pub apps: Vec<&'a App>,
    pub index: &'a ClassIndex,
    pub path: PathBuf,
    pub src: &'a str,
    pub tree: &'a Tree,
    pub scope: NameScope,
    pub settings: &'a Settings,
}

impl<'a> Ctx<'a> {
    /// `None` when Yii 2 features must stay silent in this file.
    pub fn new(ws: &'a Workspace, fc: &FileContext<'a>, path: &Path, src: &'a str, tree: &'a Tree) -> Option<Ctx<'a>> {
        if !fc.version.allows_yii2() {
            return None;
        }
        let root = fc.root?;
        Some(Ctx {
            ws,
            root,
            apps: fc.apps.clone(),
            index: &root.index,
            path: crate::eval::normalize(path),
            src,
            tree,
            scope: NameScope::from_tree(tree.root_node(), src),
            settings: &root.settings,
        })
    }

    pub fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root.path).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    pub fn severity(&self, code: &str, default: Option<Severity>) -> Option<Severity> {
        self.settings.severity(code, default)
    }

    /// Resolves `@alias/path` with the aliases of the file's applications
    /// (the first application that knows the alias wins).
    pub fn resolve_alias(&self, s: &str) -> Option<PathBuf> {
        crate::feat::aliases::resolve(&self.apps, s)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Property,
    Field,
    Method,
    File,
    Folder,
    Class,
    Value,
    Keyword,
    Constant,
    Module,
    Event,
    Reference,
    Text,
    Variable,
}

/// A completion item. `span` is the text it replaces.
#[derive(Clone, Debug)]
pub struct Item {
    pub label: String,
    pub kind: ItemKind,
    pub detail: Option<String>,
    pub doc: Option<String>,
    pub span: Span,
    /// Text to insert, when different from the label.
    pub insert: Option<String>,
    pub sort: Option<String>,
    /// Ask the editor for completions again after inserting (directories).
    pub retrigger: bool,
}

impl Item {
    pub fn new(label: impl Into<String>, kind: ItemKind, span: Span) -> Item {
        Item { label: label.into(), kind, detail: None, doc: None, span, insert: None, sort: None, retrigger: false }
    }

    pub fn detail(mut self, d: impl Into<String>) -> Item {
        let d = d.into();
        if !d.is_empty() {
            self.detail = Some(d);
        }
        self
    }

    pub fn doc(mut self, d: impl Into<String>) -> Item {
        let d = d.into();
        if !d.is_empty() {
            self.doc = Some(d);
        }
        self
    }

    pub fn insert(mut self, t: impl Into<String>) -> Item {
        self.insert = Some(t.into());
        self
    }

    pub fn sort(mut self, s: impl Into<String>) -> Item {
        self.sort = Some(s.into());
        self
    }
}

/// A place to jump to.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    pub span: Option<Span>,
}

impl Target {
    pub fn file(path: impl Into<PathBuf>) -> Target {
        Target { path: path.into(), span: None }
    }

    pub fn at(path: impl Into<PathBuf>, span: Span) -> Target {
        Target { path: path.into(), span: Some(span) }
    }
}

impl From<&crate::eval::Origin> for Target {
    fn from(o: &crate::eval::Origin) -> Target {
        Target::at(o.file.clone(), o.span)
    }
}

#[derive(Clone, Debug)]
pub struct Link {
    pub span: Span,
    pub target: Target,
    pub tooltip: String,
}

#[derive(Clone, Debug)]
pub struct Diag {
    pub span: Span,
    pub code: &'static str,
    pub message: String,
    pub severity: Severity,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Create a file with this content (fails if it exists).
    Create { path: PathBuf, content: String },
    /// Insert text at a position of an existing file.
    Insert { path: PathBuf, at: Span, text: String },
    /// Replace a range of an existing file (an empty text deletes it).
    Replace { path: PathBuf, at: Span, text: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    QuickFix,
    Refactor,
}

#[derive(Clone, Debug)]
pub struct Action {
    pub title: String,
    pub kind: ActionKind,
    pub changes: Vec<Change>,
    /// Command to run instead of (or after) the edit.
    pub command: Option<(String, Vec<serde_json::Value>)>,
    /// Diagnostic code this action fixes.
    pub fixes: Option<&'static str>,
}

/// Commands the server handles in `workspace/executeCommand`.
pub const CMD_GENERATE_STUBS: &str = "yii2.generateStubs";
pub const CMD_RELOAD: &str = "yii2.reloadProject";
pub const CMD_FILE_CONTEXT: &str = "yii2.showFileContext";
pub const COMMANDS: &[&str] = &[CMD_GENERATE_STUBS, CMD_RELOAD, CMD_FILE_CONTEXT];

/// Lists PHP view files and directories under `dir` for completion of a
/// path whose last segment is being typed.
pub fn list_dir(dir: &Path, with_ext: bool) -> Vec<(String, bool)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut out = vec![];
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            out.push((name, true));
        } else if ft.is_file() {
            if with_ext {
                out.push((name, false));
            } else if let Some(stem) = name.strip_suffix(".php") {
                out.push((stem.to_string(), false));
            }
        }
    }
    out.sort();
    out
}

/// Short markdown for a path relative to the project root.
pub fn md_path(ctx: &Ctx, p: &Path) -> String {
    format!("`{}`", ctx.rel(p))
}
