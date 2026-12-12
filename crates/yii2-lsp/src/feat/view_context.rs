//! Types inside view files: `$this` (the application's view component),
//! `$this->context` (the controller or widget that renders the view) and the
//! variables the callers pass in. Built from a reverse render index: for a
//! view file, every `render()` call in the project that may render it.
//!
//! A view rendered from another view with `$this->render()` keeps the outer
//! view's context, so nested views inherit the contexts of the outer view's
//! callers (with cycle protection and a depth cap).
//!
//! Also the caller side: the parameter names a view uses (completion in the
//! `$params` array), parameters the view needs but a call doesn't pass, and
//! passed parameters the view never uses.

use crate::doc::{self, DocMethod, DocProperty};
use crate::engine::{Action, ActionKind, Change, Ctx, Diag, Item, ItemKind, Target};
use crate::feat::infer::{self, Ty};
use crate::feat::views;
use crate::index::{view_stem, ClassInfo, MethodInfo, PropInfo, Visibility};
use crate::php;
use crate::settings::Severity;
use crate::syntax::{self, StringContext};
use crate::text::{pos_at, span_at, Span};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tree_sitter::{Node, Tree};

/// How deep nested views are followed up to their controller or widget.
const MAX_NEST: usize = 8;

pub const DIAG_MISSING_PARAM: &str = "view-missing-param";
pub const DIAG_UNUSED_PARAM: &str = "view-unused-param";

// ---------------------------------------------------------------------------
// Types as text

/// `\app\models\Post`, `\app\models\Post[]`, `\app\models\Post|null`, and the
/// query class (`\yii\db\ActiveQuery`) for a query, without generics so
/// every PHP server reads the tag.
pub fn ty_text(t: &Ty) -> String {
    if t.query {
        return format!("\\{}", t.query_class.as_deref().unwrap_or("yii\\db\\ActiveQuery").trim_start_matches('\\'));
    }
    t.display()
}

fn union_text(classes: &[String]) -> String {
    classes.iter().map(|c| format!("\\{}", c.trim_start_matches('\\'))).collect::<Vec<_>>().join("|")
}

fn types_text(types: &[Ty]) -> String {
    let mut parts: Vec<String> = vec![];
    for t in types {
        let s = ty_text(t);
        if !parts.contains(&s) {
            parts.push(s);
        }
    }
    parts.join("|")
}

fn push_unique<T: PartialEq>(v: &mut Vec<T>, x: T) {
    if !v.contains(&x) {
        v.push(x);
    }
}

// ---------------------------------------------------------------------------
// `$this`: the view component class

/// Classes of `$this` in a view of the file's applications: each one's
/// `components.view.class`, else `yii\web\View` (the core default of every
/// Yii 2 application, console ones included).
pub fn this_classes(ctx: &Ctx) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for app in &ctx.apps {
        let c = app.components.get("view").and_then(|c| c.class.clone()).unwrap_or_else(|| "yii\\web\\View".into());
        push_unique(&mut out, c.trim_start_matches('\\').to_string());
    }
    if out.is_empty() {
        out.push("yii\\web\\View".into());
    }
    out
}

/// `\yii\web\View` (or the configured classes) for a `@var` tag.
pub fn this_type_text(ctx: &Ctx) -> String {
    union_text(&this_classes(ctx))
}

fn view_component_place(ctx: &Ctx) -> Option<String> {
    ctx.apps.iter().find_map(|a| {
        let o = a.components.get("view")?.origin.as_ref()?;
        Some(format!("`{}:{}`", ctx.rel(&o.file), o.span.start.line + 1))
    })
}

// ---------------------------------------------------------------------------
// The reverse render index

/// Who a render call runs for.
#[derive(Clone, Debug, PartialEq)]
pub enum Caller {
    /// A controller, widget or other view context: it becomes `$this->context`.
    Class(String),
    /// Another view: the context stays the one of that view.
    View(PathBuf),
    /// `View::render()` without a context, or something we can't tell.
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub ty: Option<Ty>,
}

/// One render call that may render a given view.
#[derive(Clone, Debug)]
pub struct Site {
    pub file: PathBuf,
    /// Zero-based line of the call.
    pub line: u32,
    pub caller: Caller,
    pub params: Vec<Param>,
    /// Parameters are given in a way we can't list (`$params`, `...$x`).
    pub dynamic: bool,
}

type SiteCache = HashMap<(PathBuf, u64), Arc<Vec<Site>>>;

thread_local! {
    /// Views whose sites are being computed (types of passed variables can
    /// lead back to another view's sites).
    static ACTIVE: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    static SITES: RefCell<SiteCache> = RefCell::new(HashMap::new());
}

/// Reads a project file: from the index's view of the world (disk).
fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Every render call in the project that may render `view`.
pub fn sites_of(ctx: &Ctx, view: &Path) -> Arc<Vec<Site>> {
    let key = (view.to_path_buf(), ctx.index.generation());
    if let Some(s) = SITES.with(|c| c.borrow().get(&key).cloned()) {
        return s;
    }
    let busy = ACTIVE.with(|a| {
        let a = a.borrow();
        a.len() >= MAX_NEST || a.iter().any(|p| p == view)
    });
    if busy {
        return Arc::new(vec![]);
    }
    ACTIVE.with(|a| a.borrow_mut().push(view.to_path_buf()));
    let sites = Arc::new(compute_sites(ctx, view));
    ACTIVE.with(|a| a.borrow_mut().pop());
    SITES.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 256 {
            c.clear();
        }
        c.insert(key, sites.clone());
    });
    sites
}

fn compute_sites(ctx: &Ctx, view: &Path) -> Vec<Site> {
    let Some(name) = view.file_name().map(|n| n.to_string_lossy().into_owned()) else { return vec![] };
    let stem = view_stem(&name).to_string();
    let mut out = vec![];
    for file in ctx.index.files_rendering(&stem) {
        for (paths, site) in calls_in(ctx, &file).iter() {
            if paths.iter().any(|p| p == view) {
                out.push(site.clone());
            }
        }
    }
    out
}

/// Render calls of one file, with the views each may render.
type FileCalls = Arc<Vec<(Vec<PathBuf>, Site)>>;

struct CachedCalls {
    stamp: (Option<std::time::SystemTime>, u64),
    generation: u64,
    at: std::time::Instant,
    calls: FileCalls,
}

/// How long a file's calls are reused after other files changed (the types
/// of passed values can depend on them).
const CALLS_FRESH: std::time::Duration = std::time::Duration::from_secs(10);

thread_local! {
    static CALLS: RefCell<HashMap<PathBuf, CachedCalls>> = RefCell::new(HashMap::new());
    static CALLS_ACTIVE: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// The render calls of a project file (read from disk, cached until the file
/// changes).
fn calls_in(ctx: &Ctx, file: &Path) -> FileCalls {
    let Ok(meta) = std::fs::metadata(file) else { return Arc::new(vec![]) };
    let stamp = (meta.modified().ok(), meta.len());
    let generation = ctx.index.generation();
    let hit = CALLS.with(|c| {
        c.borrow()
            .get(file)
            .filter(|e| {
                e.stamp == stamp && stamp.0.is_some() && (e.generation == generation || e.at.elapsed() < CALLS_FRESH)
            })
            .map(|e| e.calls.clone())
    });
    if let Some(calls) = hit {
        return calls;
    }
    if CALLS_ACTIVE.with(|a| a.borrow().iter().any(|p| p == file)) {
        return Arc::new(vec![]);
    }
    CALLS_ACTIVE.with(|a| a.borrow_mut().push(file.to_path_buf()));
    let calls = Arc::new(compute_calls(ctx, file));
    CALLS_ACTIVE.with(|a| a.borrow_mut().pop());
    CALLS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 2048 {
            c.clear();
        }
        c.insert(
            file.to_path_buf(),
            CachedCalls { stamp, generation, at: std::time::Instant::now(), calls: calls.clone() },
        );
    });
    calls
}

fn compute_calls(ctx: &Ctx, file: &Path) -> Vec<(Vec<PathBuf>, Site)> {
    let Some(src) = read(file) else { return vec![] };
    let fc = ctx.ws.context_for(file, &src);
    if !fc.version.allows_yii2() {
        return vec![];
    }
    let Some(tree) = php::parse(&src) else { return vec![] };
    let Some(other) = Ctx::new(ctx.ws, &fc, file, &src, &tree) else { return vec![] };
    let mut out = vec![];
    for t in views::render_targets(&other) {
        if t.paths.is_empty() {
            continue;
        }
        let (params, dynamic) = passed_params(&other, t.call);
        let site = Site {
            file: other.path.clone(),
            line: pos_at(other.src, t.call.start_byte()).line,
            caller: caller_of(&other, t.call),
            params,
            dynamic,
        };
        out.push((t.paths, site));
    }
    out
}

fn arg_at<'t>(call: Node<'t>, src: &str, index: usize, name: &str) -> Option<Node<'t>> {
    let args = call.child_by_field_name("arguments")?;
    let all: Vec<Node> = php::named_children(args).into_iter().filter(|a| a.kind() == "argument").collect();
    if let Some(named) =
        all.iter().find(|a| a.child_by_field_name("name").map(|n| php::text(n, src) == name).unwrap_or(false))
    {
        return syntax::arg_value(*named);
    }
    let positional = all.get(index)?;
    if positional.child_by_field_name("name").is_some() {
        return None;
    }
    syntax::arg_value(*positional)
}

/// Who `$x->render(...)` passes as the view's context.
fn caller_of(ctx: &Ctx, call: Node) -> Caller {
    let Some(recv) = call.child_by_field_name("object") else { return Caller::Unknown };
    let recv_text = php::text(recv, ctx.src);
    let class = syntax::enclosing_class(call).and_then(|c| syntax::class_fqcn(c, ctx.src, &ctx.scope));
    if recv_text == "$this" {
        // Controller::render() and Widget::render() pass `$this`; in a view
        // `$this` is the View, which keeps its current context.
        return match class {
            Some(c) => Caller::Class(c),
            None if views::is_view_file(ctx) => Caller::View(ctx.path.clone()),
            None => Caller::Unknown,
        };
    }
    if recv_text == "$this->context" && class.is_none() && views::is_view_file(ctx) {
        return Caller::View(ctx.path.clone());
    }
    // `$this->getView()->render($view, $params, $this)`
    if let (Some(c), Some(arg)) = (class, arg_at(call, ctx.src, 2, "context")) {
        if php::text(arg, ctx.src) == "$this" {
            return Caller::Class(c);
        }
    }
    Caller::Unknown
}

/// The parameters a render call passes: `['a' => $x]` or `compact('a')`.
fn passed_params(ctx: &Ctx, call: Node) -> (Vec<Param>, bool) {
    let Some(arg) = arg_at(call, ctx.src, 1, "params") else { return (vec![], false) };
    let mut out = vec![];
    let mut dynamic = false;
    match arg.kind() {
        "array_creation_expression" => {
            for el in php::named_children(arg) {
                match element_key(el, ctx.src) {
                    Some((key, value)) => out.push(Param { name: key, ty: infer::type_of(ctx, value) }),
                    None => dynamic = true,
                }
            }
        }
        "function_call_expression" if is_function(arg, ctx.src, "compact") => {
            for (name, node) in compact_names(arg, ctx.src) {
                match name {
                    Some(n) => {
                        let ty = infer::variable_type_at(ctx, node, &n);
                        out.push(Param { name: n, ty });
                    }
                    None => dynamic = true,
                }
            }
        }
        _ => dynamic = true,
    }
    (out, dynamic)
}

/// `'key' => value` of an array element.
fn element_key<'t>(el: Node<'t>, src: &str) -> Option<(String, Node<'t>)> {
    if el.kind() != "array_element_initializer" {
        return None;
    }
    let kids = php::named_children(el);
    if kids.len() != 2 {
        return None;
    }
    Some((php::string_value(kids[0], src)?, kids[1]))
}

fn is_function(call: Node, src: &str, name: &str) -> bool {
    call.child_by_field_name("function")
        .map(|f| php::text(f, src).trim_start_matches('\\').eq_ignore_ascii_case(name))
        .unwrap_or(false)
}

/// Names given to `compact()` (`None` for a non-literal argument).
fn compact_names<'t>(call: Node<'t>, src: &str) -> Vec<(Option<String>, Node<'t>)> {
    let Some(args) = call.child_by_field_name("arguments") else { return vec![] };
    php::named_children(args)
        .into_iter()
        .filter(|a| a.kind() == "argument")
        .filter_map(|a| syntax::arg_value(a))
        .map(|v| (php::string_value(v, src), v))
        .collect()
}

// ---------------------------------------------------------------------------
// `$this->context`

#[derive(Clone, Debug, PartialEq)]
pub struct ContextEntry {
    pub class: String,
    /// The render call (file, zero-based line) that sets this context.
    pub file: PathBuf,
    pub line: u32,
    /// The outer view the context comes through, for nested views.
    pub via: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct Contexts {
    pub entries: Vec<ContextEntry>,
    /// Some caller's context is unknown.
    pub partial: bool,
    /// No caller found and the view is a layout: a controller's.
    pub layout: Option<String>,
}

impl Contexts {
    pub fn classes(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for e in &self.entries {
            push_unique(&mut out, e.class.clone());
        }
        if out.is_empty() {
            if let Some(l) = &self.layout {
                out.push(l.clone());
            }
        }
        out
    }
}

/// The classes `$this->context` may be in `view`.
pub fn contexts_of(ctx: &Ctx, view: &Path) -> Contexts {
    let mut out = Contexts::default();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue: Vec<(PathBuf, usize, Option<PathBuf>)> = vec![(view.to_path_buf(), 0, None)];
    seen.insert(view.to_path_buf());
    while let Some((v, depth, via)) = queue.pop() {
        for s in sites_of(ctx, &v).iter() {
            match &s.caller {
                Caller::Class(c) => {
                    let e = ContextEntry { class: c.clone(), file: s.file.clone(), line: s.line, via: via.clone() };
                    if !out.entries.iter().any(|x| x.class == e.class && x.file == e.file && x.line == e.line) {
                        out.entries.push(e);
                    }
                }
                Caller::View(w) => {
                    if depth + 1 >= MAX_NEST {
                        out.partial = true;
                    } else if seen.insert(w.clone()) {
                        queue.push((w.clone(), depth + 1, Some(via.clone().unwrap_or_else(|| w.clone()))));
                    }
                }
                Caller::Unknown => out.partial = true,
            }
        }
    }
    if out.entries.is_empty() && is_layout(view) {
        let web = ctx.apps.iter().any(|a| a.kind == crate::project::AppKind::Web) || ctx.apps.is_empty();
        out.layout = Some(if web { "yii\\web\\Controller" } else { "yii\\base\\Controller" }.into());
    }
    out
}

fn is_layout(view: &Path) -> bool {
    view.parent().and_then(|d| d.file_name()).map(|n| n == "layouts").unwrap_or(false)
}

/// Type of `$this->context` in the current view, when it is one class.
pub fn context_type(ctx: &Ctx) -> Option<Ty> {
    match contexts_of(ctx, &ctx.path).classes().as_slice() {
        [one] => Some(Ty::one(one.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Variables passed to the current view

#[derive(Clone, Debug, Default)]
pub struct VarInfo {
    pub types: Vec<Ty>,
    /// Some caller passes a value of unknown type.
    pub unknown: bool,
    /// Callers that don't pass it (while others do).
    pub missing_in: usize,
    /// (file, zero-based line) of the calls that pass it.
    pub from: Vec<(PathBuf, u32)>,
}

/// Variables the callers pass to `view`, with their types (unioned).
pub fn vars_of(ctx: &Ctx, view: &Path) -> BTreeMap<String, VarInfo> {
    let sites = sites_of(ctx, view);
    let mut out: BTreeMap<String, VarInfo> = BTreeMap::new();
    for s in sites.iter() {
        for p in &s.params {
            let v = out.entry(p.name.clone()).or_default();
            match &p.ty {
                Some(t) => push_unique(&mut v.types, t.clone()),
                None => v.unknown = true,
            }
            push_unique(&mut v.from, (s.file.clone(), s.line));
        }
    }
    let total = sites.iter().filter(|s| !s.dynamic).count();
    for v in out.values_mut() {
        v.missing_in = total.saturating_sub(v.from.len());
    }
    out
}

/// Type of a passed variable in the current view, when it is one type.
pub fn var_type(ctx: &Ctx, name: &str) -> Option<Ty> {
    let vars = vars_of(ctx, &ctx.path);
    match vars.get(name)?.types.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// What a view file uses: its free variables

/// Variables of a view file, from its own source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewVars {
    /// Read before (or without) being set in the file: must be passed in.
    pub required: BTreeSet<String>,
    /// Read only through `isset()`, `empty()` or `??`.
    pub optional: BTreeSet<String>,
    /// Set in the file.
    pub assigned: BTreeSet<String>,
    /// Every mention (reads, writes, `compact()` names, `@var` tags).
    pub used: BTreeSet<String>,
    /// `@var Type $name` at file level.
    pub documented: BTreeMap<String, String>,
    /// The file may use any variable (`extract()`, `$$x`, `include`, ...).
    pub dynamic: bool,
}

impl ViewVars {
    /// Names a caller may pass: documented ones and variables read without
    /// being set in the file.
    pub fn params(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.documented.keys().cloned().collect();
        out.extend(self.required.iter().cloned());
        out.extend(self.optional.iter().filter(|n| !self.assigned.contains(*n)).cloned());
        out.remove("this");
        out
    }
}

const SUPERGLOBALS: &[&str] =
    &["GLOBALS", "_SERVER", "_GET", "_POST", "_FILES", "_COOKIE", "_SESSION", "_REQUEST", "_ENV", "this", "_file_"];

/// `@var` tags (`/** @var T $x */` and the older `/* @var $x T */`).
fn var_tags(text: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for line in text.lines() {
        let Some(i) = line.find("@var") else { continue };
        let rest = line[i + 4..].trim().trim_end_matches("*/").trim();
        let mut words = rest.split_whitespace();
        let (Some(a), Some(b)) = (words.next(), words.next()) else { continue };
        let (name, ty) = if let Some(n) = a.strip_prefix('$') { (n, b) } else { (b.trim_start_matches('$'), a) };
        if b.starts_with('$') || a.starts_with('$') {
            out.push((name.to_string(), ty.to_string()));
        }
    }
    out
}

struct Walker<'s> {
    src: &'s str,
    vars: ViewVars,
    reads: BTreeSet<String>,
}

impl Walker<'_> {
    fn read(&mut self, name: &str, optional: bool) {
        if name == "_params_" {
            self.vars.dynamic = true;
            return;
        }
        if SUPERGLOBALS.contains(&name) {
            return;
        }
        self.vars.used.insert(name.to_string());
        if optional {
            self.vars.optional.insert(name.to_string());
        } else {
            self.reads.insert(name.to_string());
        }
    }

    fn assign(&mut self, name: &str) {
        if SUPERGLOBALS.contains(&name) {
            return;
        }
        self.vars.used.insert(name.to_string());
        self.vars.assigned.insert(name.to_string());
    }

    fn var_name(&self, n: Node) -> Option<String> {
        (n.kind() == "variable_name").then(|| php::text(n, self.src).trim_start_matches('$').to_string())
    }

    /// Every variable in a destructuring target is assigned.
    fn assign_all(&mut self, n: Node, skip: &[String]) {
        if let Some(name) = self.var_name(n) {
            self.assign(&name);
            return;
        }
        match n.kind() {
            "list_literal" | "array_creation_expression" | "array_element_initializer" | "pair" | "by_ref" => {
                for c in php::named_children(n) {
                    self.assign_all(c, skip);
                }
            }
            "subscript_expression" => {
                // `$a[] = 1` creates `$a`; the index is read.
                let kids = php::named_children(n);
                if let Some(base) = kids.first() {
                    self.assign_all(*base, skip);
                }
                for k in kids.iter().skip(1) {
                    self.walk(*k, false, skip);
                }
            }
            _ => self.walk(n, false, skip),
        }
    }

    fn walk(&mut self, n: Node, optional: bool, skip: &[String]) {
        match n.kind() {
            "function_definition"
            | "method_declaration"
            | "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {}
            "comment" => {
                for (name, ty) in var_tags(php::text(n, self.src)) {
                    self.vars.used.insert(name.clone());
                    self.vars.documented.insert(name, ty);
                }
            }
            "anonymous_function" => {
                for c in php::named_children(n) {
                    if c.kind() == "anonymous_function_use_clause" {
                        for v in php::named_children(c) {
                            let target =
                                if v.kind() == "by_ref" { php::named_children(v).first().copied() } else { Some(v) };
                            if let Some(name) = target.and_then(|t| self.var_name(t)) {
                                self.read(&name, true);
                            }
                        }
                    }
                }
            }
            "arrow_function" => {
                let mut inner: Vec<String> = skip.to_vec();
                if let Some(params) = n.child_by_field_name("parameters") {
                    for p in php::named_children(params) {
                        if let Some(name) = p.child_by_field_name("name").and_then(|x| self.var_name(x)) {
                            inner.push(name);
                        }
                    }
                }
                if let Some(body) = n.child_by_field_name("body") {
                    self.walk(body, optional, &inner);
                }
            }
            "scoped_property_access_expression" => {
                // `Yii::$app`: a static property, not a variable. The scope
                // may still be one (`$obj::$x`).
                if let Some(scope) = n.child_by_field_name("scope") {
                    self.walk(scope, optional, skip);
                }
            }
            "variable_name" => {
                let name = php::text(n, self.src).trim_start_matches('$').to_string();
                if !skip.contains(&name) {
                    self.read(&name, optional);
                }
            }
            "dynamic_variable_name" => {
                self.vars.dynamic = true;
                self.walk_children(n, optional, skip);
            }
            "include_expression" | "include_once_expression" | "require_expression" | "require_once_expression" => {
                self.vars.dynamic = true;
                self.walk_children(n, optional, skip);
            }
            "assignment_expression" | "reference_assignment_expression" => {
                if let Some(r) = n.child_by_field_name("right") {
                    self.walk(r, optional, skip);
                }
                if let Some(l) = n.child_by_field_name("left") {
                    self.assign_all(l, skip);
                }
            }
            "augmented_assignment_expression" => {
                let op = n.child_by_field_name("operator").map(|o| php::text(o, self.src)).unwrap_or("");
                if let Some(r) = n.child_by_field_name("right") {
                    self.walk(r, optional, skip);
                }
                if let Some(l) = n.child_by_field_name("left") {
                    self.walk(l, optional || op == "??=", skip);
                    if let Some(name) = self.var_name(l) {
                        self.assign(&name);
                    }
                }
            }
            "binary_expression" if n.child_by_field_name("operator").map(|o| o.kind() == "??").unwrap_or(false) => {
                if let Some(l) = n.child_by_field_name("left") {
                    self.walk(l, true, skip);
                }
                if let Some(r) = n.child_by_field_name("right") {
                    self.walk(r, optional, skip);
                }
            }
            "foreach_statement" => {
                let kids = php::named_children(n);
                if let Some(first) = kids.first() {
                    self.walk(*first, optional, skip);
                }
                if let Some(target) = kids.get(1) {
                    if target.kind() != "compound_statement" && target.kind() != "colon_block" {
                        self.assign_all(*target, skip);
                    }
                }
                for k in kids.iter().skip(2) {
                    self.walk(*k, optional, skip);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    if !kids.iter().skip(2).any(|k| k.id() == body.id()) {
                        self.walk(body, optional, skip);
                    }
                }
            }
            "catch_clause" => {
                if let Some(name) = n.child_by_field_name("name").and_then(|x| self.var_name(x)) {
                    self.assign(&name);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    self.walk(body, optional, skip);
                }
            }
            "global_declaration" | "static_variable_declaration" | "static_declaration" => {
                let mut stack = vec![n];
                while let Some(x) = stack.pop() {
                    if let Some(name) = self.var_name(x) {
                        self.assign(&name);
                        continue;
                    }
                    stack.extend(php::named_children(x));
                }
            }
            "unset_statement" => {
                for c in php::named_children(n) {
                    self.walk(c, true, skip);
                }
            }
            "function_call_expression" => {
                let fname = n
                    .child_by_field_name("function")
                    .map(|f| php::text(f, self.src).trim_start_matches('\\').to_ascii_lowercase())
                    .unwrap_or_default();
                let args: Vec<Node> = n
                    .child_by_field_name("arguments")
                    .map(|a| php::named_children(a).into_iter().filter(|x| x.kind() == "argument").collect())
                    .unwrap_or_default();
                match fname.as_str() {
                    "extract" | "get_defined_vars" | "eval" | "parse_str" if fname != "parse_str" || args.len() < 2 => {
                        self.vars.dynamic = true;
                        self.walk_children(n, optional, skip);
                    }
                    "isset" | "empty" => {
                        for a in args {
                            self.walk(a, true, skip);
                        }
                    }
                    "compact" => {
                        for a in args {
                            match syntax::arg_value(a).and_then(|v| php::string_value(v, self.src)) {
                                Some(name) => self.read(&name, true),
                                None => self.vars.dynamic = true,
                            }
                        }
                    }
                    "preg_match" | "preg_match_all" | "parse_str" | "settype" => {
                        let out_arg = if fname == "parse_str" { 1 } else { 2 };
                        for (i, a) in args.iter().enumerate() {
                            let value = syntax::arg_value(*a);
                            match value.and_then(|v| self.var_name(v)) {
                                Some(name) if i == out_arg => self.assign(&name),
                                _ => self.walk(*a, optional, skip),
                            }
                        }
                    }
                    _ => self.walk_children(n, optional, skip),
                }
            }
            _ => self.walk_children(n, optional, skip),
        }
    }

    fn walk_children(&mut self, n: Node, optional: bool, skip: &[String]) {
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        for k in kids {
            self.walk(k, optional, skip);
        }
    }
}

/// Free variables of a view file.
pub fn analyze(src: &str, tree: &Tree) -> ViewVars {
    let mut w = Walker { src, vars: ViewVars::default(), reads: BTreeSet::new() };
    w.walk(tree.root_node(), false, &[]);
    let mut vars = w.vars;
    vars.required = w.reads.into_iter().filter(|r| !vars.assigned.contains(r)).collect();
    vars.optional.retain(|o| !vars.required.contains(o));
    vars
}

type VarsCache = HashMap<PathBuf, (Option<std::time::SystemTime>, u64, Arc<ViewVars>)>;

thread_local! {
    static VIEW_VARS: RefCell<VarsCache> = RefCell::new(HashMap::new());
}

/// [`analyze`] for a view file on disk (cached by modification time).
pub fn view_vars_of(path: &Path) -> Option<Arc<ViewVars>> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok();
    let len = meta.len();
    if let Some(v) = VIEW_VARS.with(|c| {
        c.borrow().get(path).filter(|(m, l, _)| *m == mtime && *l == len && mtime.is_some()).map(|e| e.2.clone())
    }) {
        return Some(v);
    }
    let src = read(path)?;
    let tree = php::parse(&src)?;
    let v = Arc::new(analyze(&src, &tree));
    VIEW_VARS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 512 {
            c.clear();
        }
        c.insert(path.to_path_buf(), (mtime, len, v.clone()));
    });
    Some(v)
}

// ---------------------------------------------------------------------------
// Members of a class, for `$this->`, `$this->context->` and `$model->`

#[derive(Clone, Debug)]
enum MemberKind {
    Prop(PropInfo),
    DocProp(DocProperty),
    Method(MethodInfo),
    DocMethod(DocMethod),
}

#[derive(Clone, Debug)]
struct Member {
    name: String,
    class: Arc<ClassInfo>,
    kind: MemberKind,
}

impl Member {
    fn is_method(&self) -> bool {
        matches!(self.kind, MemberKind::Method(_) | MemberKind::DocMethod(_))
    }

    fn detail(&self) -> String {
        match &self.kind {
            MemberKind::Prop(p) => p.ty.clone().unwrap_or_default(),
            MemberKind::DocProp(p) => p.ty.clone().unwrap_or_default(),
            MemberKind::Method(m) => {
                let params: Vec<String> = m
                    .params
                    .iter()
                    .map(|p| match &p.ty {
                        Some(t) => format!("{t} ${}", p.name.trim_start_matches('$')),
                        None => format!("${}", p.name.trim_start_matches('$')),
                    })
                    .collect();
                let ret = m.ret.as_deref().map(|r| format!(": {r}")).unwrap_or_default();
                format!("{}({}){ret}", m.name, params.join(", "))
            }
            MemberKind::DocMethod(m) => {
                format!("{}(){}", m.name, m.ret.as_deref().map(|r| format!(": {r}")).unwrap_or_default())
            }
        }
    }

    fn doc(&self) -> String {
        let text = match &self.kind {
            MemberKind::Prop(p) => p.doc.clone(),
            MemberKind::DocProp(p) => p.description.clone(),
            MemberKind::Method(m) => m.doc.clone(),
            MemberKind::DocMethod(_) => String::new(),
        };
        let from = format!("From `\\{}`", self.class.name);
        if text.is_empty() {
            from
        } else {
            format!("{text}\n\n{from}")
        }
    }

    fn target(&self) -> Target {
        match &self.kind {
            MemberKind::Prop(p) => Target::at(self.class.file.clone(), p.span),
            MemberKind::Method(m) => Target::at(self.class.file.clone(), m.span),
            _ => Target::at(self.class.file.clone(), self.class.span),
        }
    }
}

/// Instance members of `class` (nearest declaration wins). `inside`: the
/// code runs inside the class (a view file runs inside `View`), so
/// protected members count too.
fn members(ctx: &Ctx, class: &str, inside: bool) -> Vec<Member> {
    let mut out: Vec<Member> = vec![];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let ok = |v: Visibility| v == Visibility::Public || (inside && v == Visibility::Protected);
    for c in ctx.index.hierarchy(class) {
        for p in &c.props {
            if !p.is_static && ok(p.visibility) && seen.insert(format!("p:{}", p.name)) {
                out.push(Member { name: p.name.clone(), class: c.clone(), kind: MemberKind::Prop(p.clone()) });
            }
        }
        for p in &c.doc_props {
            if seen.insert(format!("p:{}", p.name)) {
                out.push(Member { name: p.name.clone(), class: c.clone(), kind: MemberKind::DocProp(p.clone()) });
            }
        }
        for m in &c.methods {
            if !m.is_static
                && ok(m.visibility)
                && !m.name.starts_with("__")
                && seen.insert(format!("m:{}", m.name.to_ascii_lowercase()))
            {
                out.push(Member { name: m.name.clone(), class: c.clone(), kind: MemberKind::Method(m.clone()) });
            }
        }
        for m in &c.doc_methods {
            if !m.is_static && seen.insert(format!("m:{}", m.name.to_ascii_lowercase())) {
                out.push(Member { name: m.name.clone(), class: c.clone(), kind: MemberKind::DocMethod(m.clone()) });
            }
        }
    }
    out
}

fn find_member(ctx: &Ctx, class: &str, name: &str, method: bool, inside: bool) -> Option<Member> {
    members(ctx, class, inside)
        .into_iter()
        .find(|m| m.is_method() == method && if method { m.name.eq_ignore_ascii_case(name) } else { m.name == name })
}

// ---------------------------------------------------------------------------
// What an object expression in a view is

/// The object before `->` in a view file, as far as this feature knows it.
struct ViewObject {
    classes: Vec<String>,
    /// A class the main PHP server already knows the object as (`@var`).
    known_as: Option<String>,
    /// Code runs inside the class (`$this` in a view).
    inside: bool,
}

/// True when `node` is at the file level of a view (or in a closure there).
fn at_view_level(ctx: &Ctx, node: Node) -> bool {
    if syntax::enclosing_class(node).is_some() {
        return false;
    }
    let mut n = node.parent();
    while let Some(x) = n {
        if matches!(x.kind(), "function_definition" | "method_declaration") {
            return false;
        }
        n = x.parent();
    }
    views::is_view_file(ctx)
}

fn is_this(node: Node, src: &str) -> bool {
    node.kind() == "variable_name" && php::text(node, src) == "$this"
}

fn is_this_context(node: Node, src: &str) -> bool {
    node.kind() == "member_access_expression"
        && node.child_by_field_name("object").map(|o| is_this(o, src)).unwrap_or(false)
        && node.child_by_field_name("name").map(|n| php::text(n, src) == "context").unwrap_or(false)
}

/// Comments of a file outside functions and classes (also when a parse
/// error wraps them while the user types).
fn file_comments<'t>(tree: &'t Tree) -> Vec<Node<'t>> {
    let mut out = vec![];
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "comment" => out.push(n),
            "function_definition"
            | "method_declaration"
            | "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration"
            | "anonymous_function"
            | "arrow_function" => {}
            _ => {
                let mut c = n.walk();
                stack.extend(n.named_children(&mut c));
            }
        }
    }
    out.sort_by_key(|n| n.start_byte());
    out
}

/// A tagged type the PHP server sees for `$name` (file level).
fn tagged(ctx: &Ctx, name: &str) -> Option<String> {
    for c in file_comments(ctx.tree) {
        for (n, ty) in var_tags(php::text(c, ctx.src)) {
            if n == name {
                return Some(doc::resolve_type(&ty, &ctx.scope));
            }
        }
    }
    None
}

/// A passed variable used at view level and not set in the file.
fn passed_var(ctx: &Ctx, node: Node) -> Option<(String, VarInfo)> {
    if node.kind() != "variable_name" || is_this(node, ctx.src) {
        return None;
    }
    let name = php::text(node, ctx.src).trim_start_matches('$').to_string();
    if analyze(ctx.src, ctx.tree).assigned.contains(&name) {
        return None;
    }
    let info = vars_of(ctx, &ctx.path).remove(&name)?;
    Some((name, info))
}

fn view_object(ctx: &Ctx, obj: Node) -> Option<ViewObject> {
    if !at_view_level(ctx, obj) {
        return None;
    }
    if is_this(obj, ctx.src) {
        return Some(ViewObject { classes: this_classes(ctx), known_as: tagged(ctx, "this"), inside: true });
    }
    if is_this_context(obj, ctx.src) {
        let classes = contexts_of(ctx, &ctx.path).classes();
        return (!classes.is_empty()).then_some(ViewObject { classes, known_as: None, inside: false });
    }
    let (name, info) = passed_var(ctx, obj)?;
    let classes: Vec<String> = info.types.iter().filter(|t| !t.many && !t.query).map(|t| t.class.clone()).collect();
    if classes.is_empty() {
        return None;
    }
    Some(ViewObject { classes, known_as: tagged(ctx, &name), inside: false })
}

/// `$obj->na|`: the object node and the member name range.
fn member_at<'t>(ctx: &Ctx<'t>, offset: usize, full_word: bool) -> Option<(Node<'t>, usize, usize)> {
    let b = ctx.src.as_bytes();
    let mut start = offset.min(b.len());
    while start > 0 && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
        start -= 1;
    }
    let mut end = offset.min(b.len());
    if full_word {
        while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
            end += 1;
        }
    }
    if start < 3 || &ctx.src[start - 2..start] != "->" {
        return None;
    }
    let arrow = start - 2;
    let node = ctx.tree.root_node().descendant_for_byte_range(arrow - 1, arrow - 1)?;
    let mut obj = node;
    while let Some(p) = obj.parent() {
        if p.end_byte() > arrow || p.kind() == "program" || p.start_byte() > obj.start_byte() {
            break;
        }
        obj = p;
    }
    if obj.end_byte() != arrow {
        return None;
    }
    Some((obj, start, end))
}

fn known_member(ctx: &Ctx, known_as: Option<&str>, name: &str, method: bool) -> bool {
    match known_as {
        Some(k) => find_member(ctx, k, name, method, true).is_some(),
        None => false,
    }
}

/// Completion after `$this->`, `$this->context->` and `$var->` in a view.
pub fn complete_member(ctx: &Ctx, offset: usize) -> Vec<Item> {
    let Some((obj, start, _)) = member_at(ctx, offset, false) else { return vec![] };
    let Some(o) = view_object(ctx, obj) else { return vec![] };
    let span = span_at(ctx.src, start, offset);
    let mut out: Vec<Item> = vec![];
    for class in &o.classes {
        for m in members(ctx, class, o.inside) {
            if known_member(ctx, o.known_as.as_deref(), &m.name, m.is_method()) {
                continue;
            }
            if out.iter().any(|i| i.label == m.name) {
                continue;
            }
            let kind = if m.is_method() { ItemKind::Method } else { ItemKind::Property };
            let mut item = Item::new(m.name.clone(), kind, span).detail(m.detail()).doc(m.doc());
            item.sort = Some(format!("{}{}", if m.is_method() { 1 } else { 0 }, m.name));
            out.push(item);
        }
    }
    out
}

fn member_name_at<'t>(ctx: &Ctx<'t>, offset: usize) -> Option<(ViewObject, String, bool, Span)> {
    let (obj, start, end) = member_at(ctx, offset, true)?;
    if start == end {
        return None;
    }
    let name = ctx.src[start..end].to_string();
    let method = ctx.src[end..].trim_start().starts_with('(');
    let o = view_object(ctx, obj)?;
    Some((o, name, method, span_at(ctx.src, start, end)))
}

fn site_line(ctx: &Ctx, file: &Path, line: u32) -> String {
    format!("`{}:{}`", ctx.rel(file), line + 1)
}

fn short(class: &str) -> &str {
    class.rsplit('\\').next().unwrap_or(class)
}

fn context_markdown(ctx: &Ctx, c: &Contexts) -> String {
    let classes = c.classes();
    let mut md = format!("**`$this->context`**: `{}`", union_text(&classes).replace('|', " | "));
    if c.entries.is_empty() {
        if c.layout.is_some() {
            md.push_str("\n\nA layout: the context is the controller that uses it.");
        }
        return md;
    }
    md.push_str("\n\nRendered by:");
    for e in c.entries.iter().take(12) {
        let via = e.via.as_ref().map(|v| format!(" through `{}`", ctx.rel(v))).unwrap_or_default();
        md.push_str(&format!("\n- `{}` at {}{via}", short(&e.class), site_line(ctx, &e.file, e.line)));
    }
    if c.entries.len() > 12 {
        md.push_str(&format!("\n- and {} more", c.entries.len() - 12));
    }
    if c.partial {
        md.push_str("\n\nSome callers give no context we can tell.");
    }
    md
}

/// Hover on `$this`, `context`, members and passed variables in a view.
pub fn hover(ctx: &Ctx, offset: usize) -> Option<(String, Span)> {
    if !views::is_view_file(ctx) {
        return None;
    }
    // A member name after `->`.
    if let Some((o, name, method, span)) = member_name_at(ctx, offset) {
        let (obj, _, _) = member_at(ctx, offset, true)?;
        if !method && name == "context" && is_this(obj, ctx.src) {
            let c = contexts_of(ctx, &ctx.path);
            if c.classes().is_empty() {
                return None;
            }
            return Some((context_markdown(ctx, &c), span));
        }
        if known_member(ctx, o.known_as.as_deref(), &name, method) {
            return None;
        }
        let mut found: Vec<Member> = vec![];
        for class in &o.classes {
            if let Some(m) = find_member(ctx, class, &name, method, o.inside) {
                found.push(m);
            }
        }
        let m = found.first()?;
        let kind = if method { "method" } else { "property" };
        let mut md = format!("**{kind}** `{}`", m.detail());
        if !method && !m.detail().is_empty() {
            md = format!("**{kind}** `${name}`: `{}`", m.detail());
        }
        md.push_str(&format!("\n\n{}", m.doc()));
        return Some((md, span));
    }
    // A variable.
    let node = ctx.tree.root_node().descendant_for_byte_range(offset, offset)?;
    let var =
        if node.kind() == "variable_name" { node } else { node.parent().filter(|p| p.kind() == "variable_name")? };
    if !at_view_level(ctx, var) {
        return None;
    }
    let span = span_at(ctx.src, var.start_byte(), var.end_byte());
    if is_this(var, ctx.src) {
        if tagged(ctx, "this").is_some() {
            return None;
        }
        let mut md = format!("**`$this`**: `{}`", this_type_text(ctx).replace('|', " | "));
        match view_component_place(ctx) {
            Some(p) => md.push_str(&format!("\n\nThe `view` component, configured in {p}")),
            None => md.push_str("\n\nThe application's `view` component"),
        }
        let c = contexts_of(ctx, &ctx.path);
        if !c.classes().is_empty() {
            md.push_str(&format!("\n\n`$this->context`: `{}`", union_text(&c.classes()).replace('|', " | ")));
        }
        return Some((md, span));
    }
    let (name, info) = passed_var(ctx, var)?;
    if tagged(ctx, &name).is_some() {
        return None;
    }
    Some((var_markdown(ctx, &name, &info), span))
}

fn var_markdown(ctx: &Ctx, name: &str, info: &VarInfo) -> String {
    let ty = if info.types.is_empty() { "mixed".to_string() } else { types_text(&info.types) };
    let mut md = format!("**View parameter** `${name}`: `{}`", ty.replace('|', " | "));
    if info.unknown && !info.types.is_empty() {
        md.push_str("\n\nSome callers pass a value of unknown type.");
    }
    md.push_str("\n\nPassed by:");
    for (f, l) in info.from.iter().take(12) {
        md.push_str(&format!("\n- {}", site_line(ctx, f, *l)));
    }
    if info.missing_in > 0 {
        md.push_str(&format!("\n\nNot passed by {} other caller(s).", info.missing_in));
    }
    md
}

/// Go to a member, a context class or the calls that pass a variable.
pub fn definition(ctx: &Ctx, offset: usize) -> Vec<Target> {
    if !views::is_view_file(ctx) {
        return vec![];
    }
    if let Some((o, name, method, _)) = member_name_at(ctx, offset) {
        let Some((obj, _, _)) = member_at(ctx, offset, true) else { return vec![] };
        if !method && name == "context" && is_this(obj, ctx.src) {
            return contexts_of(ctx, &ctx.path)
                .classes()
                .iter()
                .filter_map(|c| ctx.index.get(c))
                .map(|c| Target::at(c.file.clone(), c.span))
                .collect();
        }
        if known_member(ctx, o.known_as.as_deref(), &name, method) {
            return vec![];
        }
        let mut out: Vec<Target> = vec![];
        for class in &o.classes {
            if let Some(m) = find_member(ctx, class, &name, method, o.inside) {
                push_unique(&mut out, m.target());
            }
        }
        return out;
    }
    let Some(node) = ctx.tree.root_node().descendant_for_byte_range(offset, offset) else { return vec![] };
    let var =
        if node.kind() == "variable_name" { Some(node) } else { node.parent().filter(|p| p.kind() == "variable_name") };
    let Some(var) = var.filter(|v| at_view_level(ctx, *v)) else { return vec![] };
    let Some((name, info)) = passed_var(ctx, var) else { return vec![] };
    if tagged(ctx, &name).is_some() {
        return vec![];
    }
    info.from.iter().filter_map(|(f, l)| line_target(f, *l)).collect()
}

fn line_target(file: &Path, line: u32) -> Option<Target> {
    let src = read(file)?;
    let start: usize = src.split_inclusive('\n').take(line as usize).map(str::len).sum();
    let end = src[start..].find('\n').map(|i| start + i).unwrap_or(src.len());
    let text = &src[start..end];
    let indent = text.len() - text.trim_start().len();
    Some(Target::at(file.to_path_buf(), span_at(&src, start + indent, end)))
}

// ---------------------------------------------------------------------------
// The caller side: parameters of a render call

/// The render call whose `$params` array holds this key string.
fn params_key_call<'t>(sc: &StringContext<'t>) -> Option<Node<'t>> {
    let call = sc.call()?;
    // `['ke|' => ...]`, or a bare `'ke|'` while the key is being typed.
    if sc.slots.len() != 1 || !(sc.slots[0].is_key || sc.slots[0].key.is_none()) {
        return None;
    }
    let second = call.arg_index == 1 && call.arg_name.is_none() || call.arg_name.as_deref() == Some("params");
    if !second {
        return None;
    }
    let method = call.name.to_ascii_lowercase();
    if !crate::index::RENDER_METHODS.contains(&method.as_str()) {
        return None;
    }
    Some(call.node)
}

/// Is this string a key of a render call's `$params` array?
pub fn detect_param(_ctx: &Ctx, sc: &StringContext) -> bool {
    params_key_call(sc).is_some()
}

fn targets_of<'t>(ctx: &Ctx<'t>, call: Node<'t>) -> Option<views::RenderTarget<'t>> {
    views::render_targets(ctx).into_iter().find(|t| t.call.id() == call.id())
}

/// Parameter names the target views use, for a `$params` key.
pub fn complete_param(ctx: &Ctx, sc: &StringContext) -> Vec<Item> {
    let Some(call) = params_key_call(sc) else { return vec![] };
    let Some(t) = targets_of(ctx, call) else { return vec![] };
    let present: BTreeSet<String> = arg_at(call, ctx.src, 1, "params")
        .map(|a| php::named_children(a).into_iter().filter_map(|el| element_key(el, ctx.src).map(|(k, _)| k)).collect())
        .unwrap_or_default();
    let current = sc.lit.value.clone().unwrap_or_default();
    let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
    let mut items: Vec<Item> = vec![];
    for p in t.paths.iter().filter(|p| p.is_file()) {
        let Some(v) = view_vars_of(p) else { continue };
        for name in v.params() {
            if (present.contains(&name) && name != current) || items.iter().any(|i| i.label == name) {
                continue;
            }
            let required = v.required.contains(&name);
            let detail = v.documented.get(&name).cloned().unwrap_or_default();
            let doc = format!("{} by `{}`", if required { "Used" } else { "Optionally used" }, ctx.rel(p));
            items.push(
                Item::new(name.clone(), ItemKind::Variable, span)
                    .detail(detail)
                    .doc(doc)
                    .sort(format!("{}{name}", if required { 0 } else { 1 })),
            );
        }
    }
    items
}

pub fn hover_param(ctx: &Ctx, sc: &StringContext) -> Option<String> {
    let call = params_key_call(sc)?;
    let name = sc.lit.value.as_deref()?;
    let t = targets_of(ctx, call)?;
    let mut lines = vec![];
    for p in t.paths.iter().filter(|p| p.is_file()) {
        let v = view_vars_of(p)?;
        let state = if v.required.contains(name) {
            "used"
        } else if v.optional.contains(name) || v.documented.contains_key(name) {
            "optional"
        } else if v.used.contains(name) {
            "set in the view"
        } else {
            "not used"
        };
        let ty = v.documented.get(name).map(|t| format!(" `{t}`")).unwrap_or_default();
        lines.push(format!("- `{}`: {state}{ty}", ctx.rel(p)));
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!("**View parameter** `${name}`\n\n{}", lines.join("\n")))
}

struct CallCheck<'t> {
    target: views::RenderTarget<'t>,
    params: Option<Node<'t>>,
    passed: Vec<(String, Node<'t>)>,
    missing: Vec<String>,
    unused: Vec<(String, Node<'t>)>,
}

/// Missing and unused parameters of every fully known render call.
fn check_calls<'t>(ctx: &Ctx<'t>) -> Vec<CallCheck<'t>> {
    let mut out = vec![];
    for t in views::render_targets(ctx) {
        if !t.confident || !t.complete || t.paths.is_empty() || !t.paths.iter().all(|p| p.is_file()) {
            continue;
        }
        let params = arg_at(t.call, ctx.src, 1, "params");
        let mut passed: Vec<(String, Node)> = vec![];
        let mut dynamic = false;
        match params {
            None => {
                // A named argument we don't know, or `render('x', ...$args)`.
                let n_args = t
                    .call
                    .child_by_field_name("arguments")
                    .map(|a| php::named_children(a).into_iter().filter(|x| x.kind() == "argument").count())
                    .unwrap_or(0);
                if n_args > 1 {
                    dynamic = true;
                }
            }
            Some(a) if a.kind() == "array_creation_expression" => {
                for el in php::named_children(a) {
                    match element_key(el, ctx.src) {
                        Some((k, _)) => passed.push((k, el)),
                        None => dynamic = true,
                    }
                }
            }
            Some(a) if a.kind() == "function_call_expression" && is_function(a, ctx.src, "compact") => {
                for (name, node) in compact_names(a, ctx.src) {
                    match name {
                        Some(n) => passed.push((n, node)),
                        None => dynamic = true,
                    }
                }
            }
            Some(_) => dynamic = true,
        }
        if dynamic {
            continue;
        }
        let vars: Vec<Arc<ViewVars>> = t.paths.iter().filter_map(|p| view_vars_of(p)).collect();
        if vars.len() != t.paths.len() || vars.iter().any(|v| v.dynamic) {
            continue;
        }
        let names: BTreeSet<&str> = passed.iter().map(|(k, _)| k.as_str()).collect();
        let mut missing: Vec<String> = vars[0]
            .required
            .iter()
            .filter(|r| vars.iter().all(|v| v.required.contains(*r)) && !names.contains(r.as_str()))
            .cloned()
            .collect();
        missing.sort();
        let unused: Vec<(String, Node)> = passed
            .iter()
            .filter(|(k, _)| !vars.iter().any(|v| v.used.contains(k)))
            .map(|(k, n)| (k.clone(), *n))
            .collect();
        out.push(CallCheck { target: t, params, passed, missing, unused });
    }
    out
}

fn view_names(ctx: &Ctx, paths: &[PathBuf]) -> String {
    paths.iter().map(|p| ctx.rel(p)).collect::<Vec<_>>().join(", ")
}

fn first_arg_span(ctx: &Ctx, call: Node) -> Span {
    match arg_at(call, ctx.src, 0, "view") {
        Some(a) => span_at(ctx.src, a.start_byte(), a.end_byte()),
        None => span_at(ctx.src, call.start_byte(), call.end_byte()),
    }
}

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let missing_sev = ctx.severity(DIAG_MISSING_PARAM, Some(Severity::Warning));
    let unused_sev = ctx.severity(DIAG_UNUSED_PARAM, Some(Severity::Hint));
    if missing_sev.is_none() && unused_sev.is_none() {
        return vec![];
    }
    let mut out = vec![];
    for c in check_calls(ctx) {
        if let (Some(sev), false) = (missing_sev, c.missing.is_empty()) {
            let list = c.missing.iter().map(|m| format!("${m}")).collect::<Vec<_>>().join(", ");
            out.push(Diag {
                span: first_arg_span(ctx, c.target.call),
                code: DIAG_MISSING_PARAM,
                message: format!("{} uses {list}, but this call doesn't pass it", view_names(ctx, &c.target.paths)),
                severity: sev,
            });
        }
        if let Some(sev) = unused_sev {
            for (name, node) in &c.unused {
                let key = php::named_children(*node).first().copied().unwrap_or(*node);
                out.push(Diag {
                    span: span_at(ctx.src, key.start_byte(), key.end_byte()),
                    code: DIAG_UNUSED_PARAM,
                    message: format!("{} doesn't use ${name}", view_names(ctx, &c.target.paths)),
                    severity: sev,
                });
            }
        }
    }
    out
}

/// A value for a missing parameter: the caller's variable of that name, if
/// it has one before the call, else `null`.
fn value_for(ctx: &Ctx, call: Node, name: &str) -> String {
    let scope = infer::enclosing_callable(call).unwrap_or(ctx.tree.root_node());
    let text = &ctx.src[scope.start_byte()..call.start_byte()];
    let var = format!("${name}");
    let found = text
        .match_indices(&var)
        .any(|(i, _)| !text[i + var.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'));
    if found {
        var
    } else {
        "null".into()
    }
}

fn line_indent(src: &str, at: usize) -> &str {
    let line_start = src[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line = &src[line_start..];
    &line[..line.len() - line.trim_start().len()]
}

fn add_params_action(ctx: &Ctx, c: &CallCheck) -> Option<Action> {
    if c.missing.is_empty() {
        return None;
    }
    let pairs: Vec<String> =
        c.missing.iter().map(|m| format!("'{m}' => {}", value_for(ctx, c.target.call, m))).collect();
    let (at, text) = match c.params {
        Some(arr) if arr.kind() == "array_creation_expression" => match php::named_children(arr).last() {
            Some(last) => {
                let multiline = php::text(arr, ctx.src).contains('\n');
                let sep = if multiline {
                    format!(",{}{}", eol(ctx.src), line_indent(ctx.src, last.start_byte()))
                } else {
                    ", ".into()
                };
                (last.end_byte(), format!("{sep}{}", pairs.join(&sep)))
            }
            None => {
                let open = arr.start_byte() + php::text(arr, ctx.src).find('[')? + 1;
                (open, pairs.join(", "))
            }
        },
        Some(_) => return None,
        None => {
            let first = arg_at(c.target.call, ctx.src, 0, "view")?;
            let arg = first.parent()?;
            (arg.end_byte(), format!(", [{}]", pairs.join(", ")))
        }
    };
    let title = match c.missing.as_slice() {
        [one] => format!("Pass ${one} to the view"),
        many => format!("Pass {} to the view", many.iter().map(|m| format!("${m}")).collect::<Vec<_>>().join(", ")),
    };
    Some(Action {
        title,
        kind: ActionKind::QuickFix,
        changes: vec![Change::Insert { path: ctx.path.clone(), at: span_at(ctx.src, at, at), text }],
        command: None,
        fixes: Some(DIAG_MISSING_PARAM),
    })
}

/// Removes one element of an array, with its comma.
fn remove_element(ctx: &Ctx, el: Node) -> Span {
    let next = el.next_named_sibling().filter(|n| n.kind() != "comment");
    let prev = el.prev_named_sibling().filter(|n| n.kind() != "comment");
    let (s, e) = match (prev, next) {
        (_, Some(n)) => (el.start_byte(), n.start_byte()),
        (Some(p), None) => (p.end_byte(), el.end_byte()),
        (None, None) => (el.start_byte(), el.end_byte()),
    };
    span_at(ctx.src, s, e)
}

fn remove_param_action(ctx: &Ctx, c: &CallCheck, name: &str, el: Node) -> Option<Action> {
    let is_compact = c.params.map(|p| p.kind() == "function_call_expression").unwrap_or(false);
    // In `compact('a', 'b')` the node is the string; it sits in an argument.
    let target = if is_compact { el.parent().filter(|p| p.kind() == "argument")? } else { el };
    if c.passed.len() == 1 && is_compact {
        return None;
    }
    Some(Action {
        title: format!("Remove ${name}: the view doesn't use it"),
        kind: ActionKind::QuickFix,
        changes: vec![Change::Replace { path: ctx.path.clone(), at: remove_element(ctx, target), text: String::new() }],
        command: None,
        fixes: Some(DIAG_UNUSED_PARAM),
    })
}

// ---------------------------------------------------------------------------
// Code actions

fn overlaps(node: Node, start: usize, end: usize) -> bool {
    node.start_byte() <= end && node.end_byte() >= start
}

/// Quick fixes for parameters, and `@var` tags in a view.
pub fn actions(ctx: &Ctx, start: usize, end: usize) -> Vec<Action> {
    let mut out = vec![];
    for c in check_calls(ctx) {
        if !overlaps(c.target.call, start, end) {
            continue;
        }
        if let Some(a) = add_params_action(ctx, &c) {
            out.push(a);
        }
        for (name, el) in &c.unused {
            if overlaps(*el, start, end) {
                if let Some(a) = remove_param_action(ctx, &c, name, *el) {
                    out.push(a);
                }
            }
        }
    }
    if views::is_view_file(ctx) {
        out.extend(var_tags_action(ctx));
        out.extend(context_var_action(ctx));
    }
    out
}

/// The file's line ending.
fn eol(src: &str) -> &'static str {
    if src.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Where tags go: after the `<?php` line.
fn tags_insert_point(ctx: &Ctx) -> Option<usize> {
    let open = ctx.src.find("<?php")?;
    Some(ctx.src[open..].find('\n').map(|i| open + i + 1).unwrap_or(ctx.src.len()))
}

/// An existing file-level `@var` tag for `name`: the comment and the type text range.
fn existing_tag(ctx: &Ctx, name: &str) -> Option<(usize, usize, String)> {
    for c in file_comments(ctx.tree) {
        let text = php::text(c, ctx.src);
        for (n, ty) in var_tags(text) {
            if n != name {
                continue;
            }
            let at = text.find(&format!("@var {ty}")).map(|i| i + 5).or_else(|| {
                let i = text.find(&format!("${n} {ty}"))?;
                Some(i + n.len() + 2)
            })?;
            let s = c.start_byte() + at;
            return Some((s, s + ty.len(), ty));
        }
    }
    None
}

fn same_class(a: &str, b: &str) -> bool {
    a.trim_start_matches('\\').eq_ignore_ascii_case(b.trim_start_matches('\\'))
}

/// "Add @var tags": `$this` with the configured view class and every passed
/// variable with its type. Updates `mixed` and the stock `View` classes.
fn var_tags_action(ctx: &Ctx) -> Option<Action> {
    let mut lines = String::new();
    let mut changes: Vec<Change> = vec![];
    let this_ty = this_type_text(ctx);
    match existing_tag(ctx, "this") {
        None => lines.push_str(&format!("/** @var {this_ty} $this */\n")),
        Some((s, e, ty)) => {
            let resolved = doc::resolve_type(&ty, &ctx.scope);
            let stock = same_class(&resolved, "yii\\web\\View") || same_class(&resolved, "yii\\base\\View");
            let ours = this_classes(ctx);
            if stock && !ours.iter().any(|c| same_class(c, &resolved)) {
                changes.push(Change::Replace { path: ctx.path.clone(), at: span_at(ctx.src, s, e), text: this_ty });
            }
        }
    }
    let vars = vars_of(ctx, &ctx.path);
    let own = analyze(ctx.src, ctx.tree);
    let mut names: BTreeSet<String> = vars.keys().filter(|n| own.used.contains(*n)).cloned().collect();
    names.extend(own.required.iter().cloned());
    names.extend(own.optional.iter().cloned());
    for name in names {
        if name == "this" || own.assigned.contains(&name) {
            continue;
        }
        let ty = vars
            .get(&name)
            .filter(|v| !v.types.is_empty())
            .map(|v| types_text(&v.types))
            .unwrap_or_else(|| "mixed".into());
        match existing_tag(ctx, &name) {
            None => lines.push_str(&format!("/** @var {ty} ${name} */\n")),
            Some((s, e, old)) if old.eq_ignore_ascii_case("mixed") && ty != "mixed" => {
                changes.push(Change::Replace { path: ctx.path.clone(), at: span_at(ctx.src, s, e), text: ty });
            }
            _ => {}
        }
    }
    if !lines.is_empty() {
        let at = tags_insert_point(ctx)?;
        let text = lines.replace('\n', eol(ctx.src));
        changes.insert(0, Change::Insert { path: ctx.path.clone(), at: span_at(ctx.src, at, at), text });
    }
    if changes.is_empty() {
        return None;
    }
    Some(Action {
        title: "Add @var tags for $this and the view's variables".into(),
        kind: ActionKind::Refactor,
        changes,
        command: None,
        fixes: None,
    })
}

/// "Add a typed $context variable": PHP servers can't type `$this->context`
/// through a tag, but they can type a variable.
fn context_var_action(ctx: &Ctx) -> Option<Action> {
    let classes = contexts_of(ctx, &ctx.path).classes();
    if classes.is_empty() || ctx.src.contains("= $this->context;") {
        return None;
    }
    let at = tags_insert_point(ctx)?;
    let nl = eol(ctx.src);
    let text = format!("/** @var {} $context */{nl}$context = $this->context;{nl}", union_text(&classes));
    Some(Action {
        title: "Add a typed $context variable for $this->context".into(),
        kind: ActionKind::Refactor,
        changes: vec![Change::Insert { path: ctx.path.clone(), at: span_at(ctx.src, at, at), text }],
        command: None,
        fixes: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(src: &str) -> ViewVars {
        let tree = php::parse(src).unwrap();
        analyze(src, &tree)
    }

    fn set(v: &BTreeSet<String>) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    #[test]
    fn free_variables() {
        let v = vars(
            "<?php\n/** @var \\app\\models\\Post $model */\n/* @var $title string */\n$a = 1;\n[$b, $c] = f();\n\
             foreach ($items as $k => $v) { echo $v . $a; }\necho isset($x) ? $x : '';\necho $y ?? 'z';\n\
             $f = function () use ($u) { return $q; };\n$g = fn($p) => $p + $r;\ntry {} catch (E $e) {}\n\
             preg_match('/x/', 'y', $m);\necho $model->title, $m[0], $this->title;\n\
             function helper($z) { return $w; }\n?>\n<p><?= $body ?></p>\n",
        );
        assert_eq!(set(&v.required), ["body", "items", "model", "r", "x"]);
        assert_eq!(set(&v.optional), ["u", "y"]);
        assert!(v.assigned.contains("b") && v.assigned.contains("e") && v.assigned.contains("m"));
        assert!(!v.used.contains("w") && !v.used.contains("q") && !v.used.contains("z"));
        assert!(!v.used.contains("p"));
        assert_eq!(v.documented.get("title").map(String::as_str), Some("string"));
        assert!(!v.dynamic);
        let p = v.params();
        assert!(p.contains("model") && p.contains("title") && p.contains("y") && !p.contains("a"));
    }

    #[test]
    fn dynamic_views() {
        assert!(vars("<?php extract($data); echo $x;").dynamic);
        assert!(vars("<?php echo $$name;").dynamic);
        assert!(vars("<?php include __DIR__ . '/x.php';").dynamic);
        assert!(vars("<?php echo count($_params_);").dynamic);
        assert!(!vars("<?php echo compact('a');").dynamic);
        assert!(vars("<?php echo compact('a');").used.contains("a"));
    }

    #[test]
    fn tags() {
        assert_eq!(var_tags("/** @var yii\\web\\View $this */"), [("this".to_string(), "yii\\web\\View".to_string())]);
        assert_eq!(var_tags("/* @var $this yii\\web\\View */"), [("this".to_string(), "yii\\web\\View".to_string())]);
        assert!(var_tags("/** @var string */").is_empty());
    }

    #[test]
    fn type_text() {
        assert_eq!(ty_text(&Ty::one("app\\Post")), "\\app\\Post");
        assert_eq!(ty_text(&Ty::many("app\\Post")), "\\app\\Post[]");
        assert_eq!(ty_text(&Ty::one("app\\Post").or_null()), "\\app\\Post|null");
        assert_eq!(ty_text(&Ty::query("app\\Post", None)), "\\yii\\db\\ActiveQuery");
        assert_eq!(ty_text(&Ty::query("app\\Post", Some("app\\PostQuery".into()))), "\\app\\PostQuery");
    }
}
