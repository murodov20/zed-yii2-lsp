//! View names: `$this->render('view')` in controllers, views and widgets,
//! layouts, and mailer views. Completion, go to definition, document links,
//! a diagnostic for a missing view file and a code action that creates it.
//! Also the variables a controller passes to a view (for `@var` tags).
//!
//! Nothing is evaluated at run time, so when a view path or a view name
//! depends on a condition we keep every possible value (see [`cands`]):
//! a `getViewPath()` with an `if` gives several view directories, and
//! `render($mobile ? 'index-mobile' : 'index')` gives several names. Go to
//! definition then returns every existing file and the editor lets the user
//! pick; "view not found" is reported only when none of them exists.

use crate::engine::{Action, ActionKind, Change, Ctx, Diag, Item, Link, Target};
use crate::feat::aliases;
use crate::feat::cands::{self, Strings};
use crate::feat::infer::{self, Ty};
use crate::index::ClassInfo;
use crate::php::{self, NameScope};
use crate::schema::camel2id;
use crate::settings::Severity;
use crate::syntax::{self, Call, CallKind, Place, StringContext, StringLit};
use crate::text::{span_at, Span};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tree_sitter::Node;

const RENDER_METHODS: &[&str] = &["render", "renderpartial", "renderajax", "renderfile", "rendercontent"];

/// Most "create view" quick fixes offered for one place.
const MAX_CREATE_ACTIONS: usize = 6;

/// How a view name is resolved at one place.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewBase {
    /// Directories for relative names (`'index'`). Several when the view
    /// path depends on a condition (a `getViewPath()` with an `if`).
    pub dirs: Vec<PathBuf>,
    /// Directory for names starting with `/` (the module's view path).
    pub module_dir: Option<PathBuf>,
    /// Directory for names starting with `//` (the application's view path).
    pub app_dir: Option<PathBuf>,
    /// `renderFile()`: only aliases and absolute paths.
    pub file_only: bool,
    /// We are sure about the directories (diagnostics allowed).
    pub confident: bool,
}

/// True when the current file is a view: below a `views` (or `mail`)
/// directory and declares no class.
pub fn is_view_file(ctx: &Ctx) -> bool {
    view_root_of(&ctx.path).is_some() && !declares_class(ctx.tree.root_node())
}

fn declares_class(root: Node) -> bool {
    php::named_children(root).iter().any(|n| {
        matches!(n.kind(), "class_declaration" | "interface_declaration" | "trait_declaration")
            || (n.kind() == "namespace_definition"
                && n.child_by_field_name("body").map(declares_class).unwrap_or(false))
    })
}

/// The nearest ancestor directory named `views` (or `mail`).
pub(crate) fn view_root_of(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(d) = cur {
        if matches!(d.file_name().and_then(|n| n.to_str()), Some("views" | "mail")) {
            return Some(d.to_path_buf());
        }
        cur = d.parent();
    }
    None
}

/// The application's view path: config `viewPath`, else `<basePath>/views`.
fn app_view_path(ctx: &Ctx) -> Option<PathBuf> {
    for app in &ctx.apps {
        if let Some(vp) = app.config.get("viewPath").and_then(|e| e.value.as_str()) {
            if let Some(p) = ctx.resolve_alias(vp) {
                return Some(p);
            }
        }
        if let Some(bp) = &app.base_path {
            return Some(bp.join("views"));
        }
    }
    None
}

fn theme_configured(ctx: &Ctx) -> bool {
    ctx.apps.iter().any(|a| {
        a.config
            .get("components")
            .and_then(|c| c.value.as_array())
            .and_then(|c| c.get("view"))
            .and_then(|v| v.value.as_array())
            .map(|v| v.get("theme").is_some() || v.get("renderers").is_some())
            .unwrap_or(false)
    })
}

/// View path of a controller from its file location:
/// `X/controllers/admin/PostCommentController.php` -> `X/views/admin/post-comment`.
fn controller_view_dirs(file: &Path, class_short: &str) -> Option<(PathBuf, PathBuf)> {
    let comps: Vec<&std::ffi::OsStr> = file.parent()?.iter().collect();
    let pos = comps.iter().rposition(|c| *c == "controllers")?;
    let base: PathBuf = comps[..pos].iter().collect();
    let sub: PathBuf = comps[pos + 1..].iter().collect();
    let id = camel2id(class_short.strip_suffix("Controller")?, '-');
    let module_views = base.join("views");
    Some((module_views.join(sub).join(id), module_views))
}

/// True when the project code of `class` (or of its ancestors and traits)
/// changes the view path: overrides `getViewPath()`, gives `$viewPath` a
/// default, or calls `setViewPath()` / assigns `$this->viewPath`.
fn customises_view_path(ctx: &Ctx, class: &str) -> bool {
    ctx.index.hierarchy(class).iter().take_while(|c| !c.vendor).any(|c| {
        c.method("getViewPath").is_some()
            || c.prop("viewPath").map(|p| p.default.is_some()).unwrap_or(false)
            || with_file(ctx, &c.file, |src, _| {
                let lower = src.to_ascii_lowercase();
                lower.contains("->setviewpath(") || lower.contains("$this->viewpath =")
            })
            .unwrap_or(false)
    })
}

// ---------------------------------------------------------------------------
// Custom view paths: every directory an overridden `getViewPath()` may return

/// What the default `getViewPath()` of the concrete class gives.
struct ViewPathEnv<'c, 'a> {
    ctx: &'c Ctx<'a>,
    /// The class, its traits and ancestors, nearest first (project code only:
    /// the chain stops at the first `vendor/` class).
    chain: Vec<Arc<ClassInfo>>,
    /// `parent::getViewPath()` of the framework class, as a path string.
    default: Strings,
    /// `$this->module->getViewPath()`.
    module_dir: Option<String>,
    /// `$this->id` (controllers).
    id: Option<String>,
}

/// Runs `f` with the source and syntax tree of `file` (the open buffer when
/// it is the current file).
fn with_file<R>(ctx: &Ctx, file: &Path, f: impl FnOnce(&str, Node) -> R) -> Option<R> {
    if crate::eval::normalize(file) == ctx.path {
        return Some(f(ctx.src, ctx.tree.root_node()));
    }
    let src = std::fs::read_to_string(file).ok()?;
    let tree = php::parse(&src)?;
    Some(f(&src, tree.root_node()))
}

/// The declaration node of `class` (class or trait) in a file.
fn find_class_node<'t>(root: Node<'t>, src: &str, short: &str) -> Option<Node<'t>> {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "class_declaration" | "trait_declaration")
            && n.child_by_field_name("name").map(|x| php::text(x, src) == short).unwrap_or(false)
        {
            return Some(n);
        }
        if matches!(n.kind(), "program" | "namespace_definition" | "compound_statement" | "declaration_list") {
            let mut c = n.walk();
            stack.extend(n.named_children(&mut c));
        }
    }
    None
}

fn find_method_node<'t>(class: Node<'t>, src: &str, name: &str) -> Option<Node<'t>> {
    let body = class.child_by_field_name("body")?;
    php::named_children(body).into_iter().find(|m| {
        m.kind() == "method_declaration"
            && m.child_by_field_name("name").map(|n| php::text(n, src).eq_ignore_ascii_case(name)).unwrap_or(false)
    })
}

/// Expressions of every `return` in a function body (nested closures skipped).
fn returns_of(function: Node) -> Vec<Node> {
    let mut out = vec![];
    let Some(body) = function.child_by_field_name("body") else { return out };
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "anonymous_function" | "arrow_function" | "function_definition" | "class_declaration") {
            continue;
        }
        if n.kind() == "return_statement" {
            if let Some(e) = php::named_children(n).into_iter().next() {
                out.push(e);
            }
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out.sort_by_key(|n| n.start_byte());
    out
}

fn is_this_member(node: Node, src: &str, member: &str) -> bool {
    node.kind() == "member_access_expression"
        && node.child_by_field_name("object").map(|o| php::text(o, src) == "$this").unwrap_or(false)
        && node.child_by_field_name("name").map(|n| php::text(n, src) == member).unwrap_or(false)
}

fn is_call_on(node: Node, src: &str, object: &str, method: &str) -> bool {
    node.kind() == "member_call_expression"
        && node.child_by_field_name("object").map(|o| php::text(o, src) == object).unwrap_or(false)
        && node.child_by_field_name("name").map(|n| php::text(n, src).eq_ignore_ascii_case(method)).unwrap_or(false)
}

impl ViewPathEnv<'_, '_> {
    /// Answers for the Yii-specific parts of a view path expression.
    /// `parent_level` is where `parent::getViewPath()` continues in the chain.
    fn hook(&self, node: Node, src: &str, parent_level: Option<usize>, depth: usize) -> Option<Strings> {
        let text = php::text(node, src);
        match node.kind() {
            "scoped_call_expression" => {
                let scope = node.child_by_field_name("scope").map(|s| php::text(s, src).to_ascii_lowercase());
                let name = node.child_by_field_name("name").map(|s| php::text(s, src).to_ascii_lowercase());
                if scope.as_deref() == Some("parent") && name.as_deref() == Some("getviewpath") {
                    return Some(match parent_level {
                        Some(level) => self.getter_from(level, depth + 1),
                        None => self.default.clone(),
                    });
                }
                None
            }
            "member_call_expression" => {
                if is_call_on(node, src, "$this->module", "getViewPath") {
                    return Some(self.module_dir.clone().map(Strings::one).unwrap_or_else(Strings::unknown));
                }
                if is_call_on(node, src, "$this", "getViewPath") {
                    return Some(Strings::unknown());
                }
                None
            }
            "member_access_expression" => {
                if text == "$this->module->viewPath" {
                    return Some(self.module_dir.clone().map(Strings::one).unwrap_or_else(Strings::unknown));
                }
                if is_this_member(node, src, "id") {
                    return Some(self.id.clone().map(Strings::one).unwrap_or_else(Strings::unknown));
                }
                if is_this_member(node, src, "viewPath") {
                    return Some(Strings::unknown());
                }
                None
            }
            _ => None,
        }
    }

    /// What `getViewPath()` returns when looked up from `level` in the chain.
    fn getter_from(&self, level: usize, depth: usize) -> Strings {
        if depth > 6 {
            return Strings::unknown();
        }
        for (i, c) in self.chain.iter().enumerate().skip(level) {
            if c.method("getViewPath").is_none() {
                continue;
            }
            let short = c.short_name().to_string();
            let file = c.file.clone();
            let ctx = self.ctx;
            let r = with_file(ctx, &file, |src, root| {
                let Some(method) =
                    find_class_node(root, src, &short).and_then(|cl| find_method_node(cl, src, "getViewPath"))
                else {
                    return Strings::unknown();
                };
                let scope = NameScope::from_tree(root, src);
                let hook = |n: Node| self.hook(n, src, Some(i + 1), depth);
                let mut out = Strings::default();
                let returns = returns_of(method);
                if returns.is_empty() {
                    out.incomplete = true;
                }
                for r in returns {
                    let mut ev = cands::Eval::new(src, &file, &scope, &ctx.apps).with_hook(&hook);
                    out.union(ev.eval(r));
                }
                out
            });
            return r.unwrap_or_else(Strings::unknown);
        }
        self.default.clone()
    }

    /// Values given by `public $viewPath = '...'`, `$this->viewPath = ...` and
    /// `$this->setViewPath(...)` anywhere in the project classes of the chain.
    fn assigned_paths(&self) -> Strings {
        let mut out = Strings::default();
        for c in &self.chain {
            if let Some(v) = c.prop("viewPath").and_then(|p| p.default.as_ref()) {
                match v.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => out.incomplete = true,
                }
            }
            let short = c.short_name().to_string();
            let file = c.file.clone();
            let ctx = self.ctx;
            let found = with_file(ctx, &file, |src, root| {
                let mut found = Strings::default();
                let Some(class) = find_class_node(root, src, &short) else { return found };
                let scope = NameScope::from_tree(root, src);
                let hook = |n: Node| self.hook(n, src, None, 0);
                let mut stack = vec![class];
                while let Some(n) = stack.pop() {
                    let value = if n.kind() == "assignment_expression"
                        && n.child_by_field_name("left").map(|l| is_this_member(l, src, "viewPath")).unwrap_or(false)
                    {
                        n.child_by_field_name("right")
                    } else if is_call_on(n, src, "$this", "setViewPath") {
                        n.child_by_field_name("arguments")
                            .and_then(|a| php::named_children(a).into_iter().find(|x| x.kind() == "argument"))
                    } else {
                        None
                    };
                    if let Some(v) = value {
                        let mut ev = cands::Eval::new(src, &file, &scope, &ctx.apps).with_hook(&hook);
                        found.union(ev.eval(v));
                    }
                    let mut cur = n.walk();
                    stack.extend(n.named_children(&mut cur));
                }
                found
            });
            if let Some(f) = found {
                out.union(f);
            }
        }
        out
    }
}

/// A path string from a view path expression: alias or absolute path.
fn to_dir(ctx: &Ctx, s: &str) -> Option<PathBuf> {
    let s = s.trim_end_matches(['/', '\\']);
    let p = if s.starts_with('@') { ctx.resolve_alias(s)? } else { PathBuf::from(s) };
    (p.is_absolute() || p.has_root()).then(|| crate::eval::normalize(&p))
}

/// Every directory the view path of `fqcn` may be, when the class (or one
/// of its project ancestors) customises it. The second value is false when
/// some branch could not be evaluated.
fn custom_view_dirs(
    ctx: &Ctx,
    fqcn: &str,
    default: &Path,
    module_dir: Option<&Path>,
    id: Option<&str>,
) -> (Vec<PathBuf>, bool) {
    // One file asks this for every render call; the answer only changes when
    // the buffer or the class index does.
    let src_hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        ctx.src.hash(&mut h);
        h.finish()
    };
    let key = (src_hash, ctx.index.generation(), ctx.path.clone(), fqcn.to_string());
    if let Some(hit) = DIRS_CACHE.with(|c| c.borrow().as_ref().filter(|(k, _)| *k == key).map(|(_, v)| v.clone())) {
        return hit;
    }
    let out = compute_custom_view_dirs(ctx, fqcn, default, module_dir, id);
    DIRS_CACHE.with(|c| *c.borrow_mut() = Some((key, out.clone())));
    out
}

type DirsKey = (u64, u64, PathBuf, String);
type DirsEntry = Option<(DirsKey, (Vec<PathBuf>, bool))>;

thread_local! {
    static DIRS_CACHE: std::cell::RefCell<DirsEntry> = const { std::cell::RefCell::new(None) };
}

fn compute_custom_view_dirs(
    ctx: &Ctx,
    fqcn: &str,
    default: &Path,
    module_dir: Option<&Path>,
    id: Option<&str>,
) -> (Vec<PathBuf>, bool) {
    let chain: Vec<Arc<ClassInfo>> = ctx.index.hierarchy(fqcn).into_iter().take_while(|c| !c.vendor).collect();
    let mut env = ViewPathEnv {
        ctx,
        chain,
        default: Strings::one(default.to_string_lossy().into_owned()),
        module_dir: module_dir.map(|d| d.to_string_lossy().into_owned()),
        id: id.map(str::to_string),
    };
    // A path set with `setViewPath()` / `$this->viewPath =` replaces the
    // default; it may be conditional, so both stay.
    let assigned = env.assigned_paths();
    env.default.union(assigned);
    let all = env.getter_from(0, 0);
    let mut complete = !all.incomplete;
    let mut dirs: Vec<PathBuf> = vec![];
    for v in &all.values {
        match to_dir(ctx, v) {
            Some(d) if !dirs.contains(&d) => dirs.push(d),
            Some(_) => {}
            None => complete = false,
        }
    }
    let complete = complete && !dirs.is_empty();
    (dirs, complete)
}

/// Base for `$this->render()` inside the current file at `node`.
fn base_for_this(ctx: &Ctx, node: Node) -> Option<ViewBase> {
    let app_dir = app_view_path(ctx);
    let theme = theme_configured(ctx);
    if let Some(class_node) = syntax::enclosing_class(node) {
        let fqcn = syntax::class_fqcn(class_node, ctx.src, &ctx.scope)?;
        let short = fqcn.rsplit('\\').next().unwrap_or(&fqcn).to_string();
        let is_controller = ctx.index.is_a(&fqcn, "yii\\base\\Controller");
        let is_widget = ctx.index.is_a(&fqcn, "yii\\base\\Widget");
        if is_controller || (short.ends_with("Controller") && !is_widget) {
            let (dir, module_dir) = controller_view_dirs(&ctx.path, &short)?;
            let (dirs, complete) = if customises_view_path(ctx, &fqcn) {
                let id = dir.file_name().map(|n| n.to_string_lossy().into_owned());
                custom_view_dirs(ctx, &fqcn, &dir, Some(&module_dir), id.as_deref())
            } else {
                (vec![dir], true)
            };
            return Some(ViewBase {
                confident: complete && !theme && module_dir.is_dir(),
                dirs,
                module_dir: Some(module_dir),
                app_dir,
                file_only: false,
            });
        }
        if is_widget {
            let dir = ctx.path.parent()?.join("views");
            let (dirs, complete) = if customises_view_path(ctx, &fqcn) {
                custom_view_dirs(ctx, &fqcn, &dir, None, None)
            } else {
                let ok = dir.is_dir();
                (vec![dir], ok)
            };
            return Some(ViewBase { confident: complete && !theme, dirs, module_dir: None, app_dir, file_only: false });
        }
        return None;
    }
    if is_view_file(ctx) {
        let module_dir = view_root_of(&ctx.path);
        return Some(ViewBase {
            confident: !theme,
            dirs: ctx.path.parent().map(Path::to_path_buf).into_iter().collect(),
            module_dir,
            app_dir,
            file_only: false,
        });
    }
    None
}

fn mailer_view_path(ctx: &Ctx) -> Option<PathBuf> {
    for app in &ctx.apps {
        let vp = app
            .config
            .get("components")
            .and_then(|c| c.value.as_array())
            .and_then(|c| c.get("mailer"))
            .and_then(|m| m.value.as_array())
            .and_then(|m| m.get("viewPath"))
            .and_then(|v| v.value.as_str())
            .unwrap_or("@app/mail");
        if let Some(p) = ctx.resolve_alias(vp) {
            return Some(p);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Where a view name is given

/// Walks up from an expression through the places that pass a value on
/// unchanged: parentheses, both branches of `?:`, both sides of `??` and the
/// arms of `match`. Returns the outermost such expression.
pub fn transparent_top(node: Node) -> Node {
    let mut n = node;
    loop {
        let Some(p) = n.parent() else { return n };
        let up = match p.kind() {
            "parenthesized_expression" => Some(p),
            "conditional_expression" => {
                let is_branch = p.child_by_field_name("body").map(|b| b.id() == n.id()).unwrap_or(false)
                    || p.child_by_field_name("alternative").map(|b| b.id() == n.id()).unwrap_or(false)
                    || (p.child_by_field_name("body").is_none()
                        && p.child_by_field_name("condition").map(|b| b.id() == n.id()).unwrap_or(false));
                is_branch.then_some(p)
            }
            "binary_expression" => {
                let op = p.child_by_field_name("operator").map(|o| o.kind() == "??").unwrap_or(false);
                op.then_some(p)
            }
            "match_conditional_expression" | "match_default_expression" => {
                let is_value = p.child_by_field_name("return_expression").map(|r| r.id() == n.id()).unwrap_or(false);
                if is_value {
                    p.parent().and_then(|b| b.parent()).filter(|m| m.kind() == "match_expression")
                } else {
                    None
                }
            }
            _ => None,
        };
        match up {
            Some(u) => n = u,
            None => return n,
        }
    }
}

/// The `argument` node a value ends up in: directly, through
/// [`transparent_top`] wrappers, or through a local variable that is passed
/// on (`$view = 'a'; ... render($view)`).
fn flowing_argument<'t>(node: Node<'t>, src: &str, depth: usize) -> Vec<Node<'t>> {
    let top = transparent_top(node);
    let Some(p) = top.parent() else { return vec![] };
    match p.kind() {
        "argument" => vec![p],
        "assignment_expression" if depth < 3 => {
            let (Some(left), Some(right)) = (p.child_by_field_name("left"), p.child_by_field_name("right")) else {
                return vec![];
            };
            if right.id() != top.id() || left.kind() != "variable_name" {
                return vec![];
            }
            let name = php::text(left, src);
            let Some(scope) = cands::scope_of(p) else { return vec![] };
            let mut out = vec![];
            let mut stack = vec![scope];
            while let Some(n) = stack.pop() {
                if n.id() != scope.id()
                    && matches!(
                        n.kind(),
                        "anonymous_function" | "arrow_function" | "function_definition" | "method_declaration"
                    )
                {
                    continue;
                }
                if n.kind() == "variable_name" && php::text(n, src) == name && n.id() != left.id() {
                    let is_assign_target = n
                        .parent()
                        .filter(|q| matches!(q.kind(), "assignment_expression" | "augmented_assignment_expression"))
                        .and_then(|q| q.child_by_field_name("left"))
                        .map(|l| l.id() == n.id())
                        .unwrap_or(false);
                    if !is_assign_target {
                        out.extend(flowing_argument(n, src, depth + 1));
                    }
                }
                let mut c = n.walk();
                stack.extend(n.named_children(&mut c));
            }
            out.sort_by_key(|a| a.start_byte());
            out.dedup_by_key(|a| a.id());
            out
        }
        _ => vec![],
    }
}

/// A [`Call`] for the call that `argument` belongs to.
fn call_of_argument<'t>(ctx: &Ctx, argument: Node<'t>) -> Option<Call<'t>> {
    let args = argument.parent()?;
    let call = args.parent()?;
    let arg_nodes: Vec<Node> = php::named_children(args).into_iter().filter(|a| a.kind() == "argument").collect();
    let arg_index = arg_nodes.iter().position(|a| a.id() == argument.id())?;
    let arg_name = argument.child_by_field_name("name").map(|n| php::text(n, ctx.src).to_string());
    syntax::describe_call(call, ctx.src, &ctx.scope, arg_index, arg_name, arg_nodes)
}

/// A view-name argument: `$this->render(<here>)` and friends.
fn detect_call(ctx: &Ctx, call: &Call) -> Option<ViewBase> {
    let name = call.name.to_ascii_lowercase();
    let first_arg = call.arg_index == 0 || call.arg_name.as_deref() == Some("view");
    if call.kind != CallKind::Method || !first_arg || !RENDER_METHODS.contains(&name.as_str()) {
        return None;
    }
    if name == "rendercontent" {
        return None;
    }
    let recv = call.receiver_node?;
    let recv_text = php::text(recv, ctx.src);
    let file_only = name == "renderfile";
    let mut base = if recv_text == "$this" {
        base_for_this(ctx, recv)?
    } else if syntax::is_component_receiver(recv, ctx.src, &ctx.scope, "view")
        || recv_text == "$this->view"
        || recv_text == "$this->getView()"
    {
        // View::render() without a context: only absolute names work.
        ViewBase { dirs: vec![], module_dir: None, app_dir: app_view_path(ctx), file_only: false, confident: false }
    } else {
        return None;
    };
    if file_only {
        base.file_only = true;
        base.dirs.clear();
    }
    Some(base)
}

/// Recognises a view-name string and how to resolve it.
pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<ViewBase> {
    detect_with_call(ctx, sc).map(|(b, _)| b)
}

/// Like [`detect`], also giving the render call the string ends up in.
fn detect_with_call<'t>(ctx: &Ctx, sc: &StringContext<'t>) -> Option<(ViewBase, Option<Node<'t>>)> {
    if let Some(call) = sc.call() {
        let name = call.name.to_ascii_lowercase();
        if call.kind == CallKind::Method && name == "compose" {
            // Mailer views: compose('view') or compose(['html' => 'a', 'text' => 'b']).
            let first_arg = sc.is_direct_arg(0) || (sc.slots.is_empty() && call.arg_name.as_deref() == Some("view"));
            let ok_arg = first_arg
                || (call.arg_index == 0
                    && sc.slots.len() == 1
                    && !sc.slots[0].is_key
                    && matches!(sc.slots[0].key.as_deref(), Some("html" | "text")));
            let recv = call.receiver_node?;
            let is_mailer = syntax::is_component_receiver(recv, ctx.src, &ctx.scope, "mailer")
                || infer::type_of(ctx, recv)
                    .map(|t| ctx.index.is_a(&t.class, "yii\\mail\\BaseMailer"))
                    .unwrap_or(false);
            if ok_arg && is_mailer {
                let dir = mailer_view_path(ctx);
                return Some((
                    ViewBase {
                        confident: dir.as_ref().map(|d| d.is_dir()).unwrap_or(false),
                        dirs: dir.into_iter().collect(),
                        module_dir: None,
                        app_dir: app_view_path(ctx),
                        file_only: false,
                    },
                    Some(call.node),
                ));
            }
            return None;
        }
        if !sc.slots.is_empty() {
            return None;
        }
        return detect_call(ctx, call).map(|b| (b, Some(call.node)));
    }
    // Not a direct argument: a branch of `?:`/`??`/`match`, or a variable
    // that is passed to `render()` later on.
    if !sc.slots.is_empty() {
        return None;
    }
    for argument in flowing_argument(sc.lit.node, ctx.src, 0) {
        let Some(call) = call_of_argument(ctx, argument) else { continue };
        if let Some(b) = detect_call(ctx, &call) {
            return Some((b, Some(call.node)));
        }
    }
    None
}

/// Resolves a view name (`index`, `/site/x`, `//layouts/main`, `@app/x`) to
/// every file it may mean, one per candidate view directory.
pub fn resolve_all(ctx: &Ctx, base: &ViewBase, name: &str) -> Vec<PathBuf> {
    if name.is_empty() || name.contains('$') || name.contains('{') {
        return vec![];
    }
    let found: Vec<PathBuf> = if name.starts_with('@') {
        ctx.resolve_alias(name).into_iter().collect()
    } else if base.file_only {
        let p = PathBuf::from(name);
        if !p.is_absolute() {
            return vec![];
        }
        vec![p]
    } else if let Some(rest) = name.strip_prefix("//") {
        base.app_dir.iter().map(|d| d.join(rest)).collect()
    } else if let Some(rest) = name.strip_prefix('/') {
        base.module_dir.as_ref().or(base.app_dir.as_ref()).map(|d| d.join(rest)).into_iter().collect()
    } else {
        base.dirs.iter().map(|d| d.join(name)).collect()
    };
    let mut out: Vec<PathBuf> = vec![];
    for p in found {
        let p = if p.extension().is_none() { p.with_extension("php") } else { p };
        let p = crate::eval::normalize(&p);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Every file several names may mean.
fn resolve_names(ctx: &Ctx, base: &ViewBase, names: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    for n in names {
        for p in resolve_all(ctx, base, n) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

pub fn complete(ctx: &Ctx, sc: &StringContext, base: &ViewBase) -> Vec<Item> {
    let lit = &sc.lit;
    if lit.prefix.starts_with('@') {
        return aliases::complete(ctx, lit, true);
    }
    if base.file_only {
        return vec![];
    }
    let dir_text = match lit.prefix.rfind('/') {
        Some(i) => &lit.prefix[..=i],
        None => "",
    };
    let dirs: Vec<PathBuf> = if let Some(rest) = dir_text.strip_prefix("//") {
        base.app_dir.iter().map(|d| d.join(rest)).collect()
    } else if let Some(rest) = dir_text.strip_prefix('/') {
        base.module_dir.as_ref().or(base.app_dir.as_ref()).map(|d| d.join(rest)).into_iter().collect()
    } else {
        base.dirs.iter().map(|d| d.join(dir_text)).collect()
    };
    let (s, e) = aliases::segment(lit, ctx.src);
    let many = dirs.len() > 1;
    let mut out: Vec<Item> = vec![];
    for dir in &dirs {
        let detail = if many { format!("view in {}", ctx.rel(dir)) } else { "view".to_string() };
        for item in aliases::path_items(ctx, dir, s, e, false, &detail) {
            match out.iter_mut().find(|i| i.label == item.label) {
                // The same name in two view paths: one item that says so.
                Some(existing) => {
                    if let Some(d) = &mut existing.detail {
                        if !d.contains(" and ") && many {
                            d.push_str(&format!(" and {}", ctx.rel(dir)));
                        }
                    }
                }
                None => out.push(item),
            }
        }
    }
    out
}

pub fn definition(ctx: &Ctx, sc: &StringContext, base: &ViewBase) -> Vec<Target> {
    let Some(name) = sc.lit.value.as_deref() else { return vec![] };
    resolve_all(ctx, base, name).into_iter().filter(|p| p.is_file()).map(Target::file).collect()
}

fn candidate_lines(ctx: &Ctx, paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| {
            let state = if p.is_file() { "" } else { " (does not exist)" };
            format!("- `{}`{state}", ctx.rel(p))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn hover(ctx: &Ctx, sc: &StringContext, base: &ViewBase) -> Option<String> {
    let name = sc.lit.value.as_deref()?;
    let paths = resolve_all(ctx, base, name);
    match paths.as_slice() {
        [] => None,
        [p] => {
            let state = if p.is_file() { "" } else { " (does not exist)" };
            Some(format!("**Yii view** `{}`{state}", ctx.rel(p)))
        }
        _ => Some(format!(
            "**Yii view**, one of {} (the view path depends on a condition):\n\n{}",
            paths.len(),
            candidate_lines(ctx, &paths)
        )),
    }
}

// ---------------------------------------------------------------------------
// A view name given by an expression: `render($view)`, `render('a/' . $x)`

/// The first argument of a render call that is not a plain string, with the
/// view names it may hold.
pub struct ViewExpr<'t> {
    pub node: Node<'t>,
    pub base: ViewBase,
    pub names: Strings,
    pub call: Node<'t>,
}

fn plain_literal(node: Node) -> bool {
    let mut n = node;
    while n.kind() == "parenthesized_expression" {
        match php::named_children(n).last() {
            Some(inner) => n = *inner,
            None => return false,
        }
    }
    matches!(n.kind(), "string" | "encapsed_string")
}

fn view_expr_of<'t>(ctx: &Ctx, argument: Node<'t>) -> Option<ViewExpr<'t>> {
    let call = call_of_argument(ctx, argument)?;
    let base = detect_call(ctx, &call)?;
    let value = syntax::arg_value(argument)?;
    if plain_literal(value) {
        return None;
    }
    let names = cands::Eval::new(ctx.src, &ctx.path, &ctx.scope, &ctx.apps).eval(value);
    Some(ViewExpr { node: value, base, names, call: call.node })
}

/// The view-name expression around `offset`, if any.
pub fn expr_at<'t>(ctx: &Ctx<'t>, offset: usize) -> Option<ViewExpr<'t>> {
    let mut n = ctx.tree.root_node().descendant_for_byte_range(offset, offset)?;
    loop {
        if n.kind() == "argument" {
            if let Some(e) = view_expr_of(ctx, n) {
                return Some(e);
            }
        }
        if n.kind().ends_with("_statement") || matches!(n.kind(), "method_declaration" | "function_definition") {
            return None;
        }
        n = n.parent()?;
    }
}

/// Every render call whose view is given by an expression.
fn view_exprs<'t>(ctx: &Ctx<'t>) -> Vec<ViewExpr<'t>> {
    let mut out = vec![];
    let mut stack = vec![ctx.tree.root_node()];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "member_call_expression" | "nullsafe_member_call_expression") {
            if let Some(first) = n
                .child_by_field_name("arguments")
                .and_then(|a| php::named_children(a).into_iter().find(|x| x.kind() == "argument"))
            {
                if let Some(e) = view_expr_of(ctx, first) {
                    out.push(e);
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out.sort_by_key(|e| e.node.start_byte());
    out
}

pub fn expr_definition(ctx: &Ctx, e: &ViewExpr) -> Vec<Target> {
    resolve_names(ctx, &e.base, &e.names.values).into_iter().filter(|p| p.is_file()).map(Target::file).collect()
}

pub fn expr_hover(ctx: &Ctx, e: &ViewExpr) -> Option<(String, Span)> {
    let paths = resolve_names(ctx, &e.base, &e.names.values);
    let span = span_at(ctx.src, e.node.start_byte(), e.node.end_byte());
    if paths.is_empty() {
        return None;
    }
    let mut md = format!("**Yii view**, one of {}:\n\n{}", paths.len(), candidate_lines(ctx, &paths));
    if e.names.incomplete {
        md.push_str("\n\nOther values are only known at run time.");
    }
    Some((md, span))
}

/// Every view-name string in the file, with its base, the render call it
/// ends up in, and whether it is the call's argument itself.
pub(crate) fn view_strings<'t>(ctx: &Ctx<'t>) -> Vec<(StringLit<'t>, ViewBase, Option<Node<'t>>, bool)> {
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let direct = sc.call().is_some();
        if let Some((base, call)) = detect_with_call(ctx, &sc) {
            out.push((sc.lit, base, call, direct));
        }
    }
    out
}

pub fn links(ctx: &Ctx) -> Vec<Link> {
    let mut out = vec![];
    for (lit, base, _, _) in view_strings(ctx) {
        let Some(name) = lit.value.as_deref() else { continue };
        if name.starts_with('@') {
            continue; // the alias feature links these
        }
        // A link has one target: with several existing candidates, go to
        // definition (which lists them all) is the way in.
        let existing: Vec<PathBuf> = resolve_all(ctx, &base, name).into_iter().filter(|p| p.is_file()).collect();
        if let [p] = existing.as_slice() {
            out.push(Link {
                span: span_at(ctx.src, lit.content_start, lit.content_end),
                tooltip: ctx.rel(p),
                target: Target::file(p.clone()),
            });
        }
    }
    out
}

pub const DIAG_VIEW_NOT_FOUND: &str = "view-not-found";

/// Missing-view message for the candidates of one place, or `None` when one
/// of them exists (or none is inside the project).
fn missing_message(ctx: &Ctx, paths: &[PathBuf]) -> Option<String> {
    if paths.is_empty() || paths.iter().any(|p| p.is_file()) {
        return None;
    }
    if !paths.iter().any(|p| p.parent().map(|d| d.starts_with(&ctx.root.path)).unwrap_or(false)) {
        return None;
    }
    Some(match paths {
        [p] => format!("View file not found: {}", ctx.rel(p)),
        _ => format!(
            "View file not found in any of {} places: {}",
            paths.len(),
            paths.iter().map(|p| ctx.rel(p)).collect::<Vec<_>>().join(", ")
        ),
    })
}

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_VIEW_NOT_FOUND, Some(Severity::Warning)) else { return vec![] };
    let mut out = vec![];
    // A plain string argument: missing when no view path has the file.
    for (lit, base, _, direct) in view_strings(ctx) {
        if !base.confident || !direct {
            continue;
        }
        let Some(name) = lit.value.as_deref() else { continue };
        if let Some(message) = missing_message(ctx, &resolve_all(ctx, &base, name)) {
            out.push(Diag {
                span: span_at(ctx.src, lit.content_start, lit.content_end),
                code: DIAG_VIEW_NOT_FOUND,
                message,
                severity: sev,
            });
        }
    }
    // A name given by an expression: reported only when every value is known
    // and none of the files exists.
    for e in view_exprs(ctx) {
        if !e.base.confident || e.names.incomplete || e.names.is_empty() {
            continue;
        }
        if let Some(message) = missing_message(ctx, &resolve_names(ctx, &e.base, &e.names.values)) {
            out.push(Diag {
                span: span_at(ctx.src, e.node.start_byte(), e.node.end_byte()),
                code: DIAG_VIEW_NOT_FOUND,
                message,
                severity: sev,
            });
        }
    }
    out
}

/// `/** @var Type $name */` lines for the variables passed in `params`.
fn var_lines(ctx: &Ctx, params: Option<Node>) -> String {
    let mut lines = String::from("/** @var yii\\web\\View $this */\n");
    let Some(arr) = params.filter(|p| p.kind() == "array_creation_expression") else { return lines };
    for el in php::named_children(arr) {
        let kids = php::named_children(el);
        if kids.len() < 2 {
            continue;
        }
        let Some(key) = php::string_value(kids[0], ctx.src) else { continue };
        if key == "this" {
            continue;
        }
        let ty = infer::type_of(ctx, kids[1])
            .map(|t| format!("{}{}", t.class, if t.many { "[]" } else { "" }))
            .unwrap_or_else(|| "mixed".into());
        lines.push_str(&format!("/** @var {ty} ${key} */\n"));
    }
    lines
}

/// The `$params` argument (second) of a render call node.
fn params_of_call(call: Node) -> Option<Node> {
    let args = call.child_by_field_name("arguments")?;
    let second = php::named_children(args).into_iter().filter(|a| a.kind() == "argument").nth(1)?;
    syntax::arg_value(second)
}

/// "Create view" quick fixes, one per candidate file, when none exists.
fn create_actions(ctx: &Ctx, paths: &[PathBuf], call: Option<Node>, out: &mut Vec<Action>) {
    if paths.iter().any(|p| p.exists()) {
        return;
    }
    let content = format!("<?php\n\n{}\n?>\n", var_lines(ctx, call.and_then(params_of_call)));
    for p in paths.iter().filter(|p| p.starts_with(&ctx.root.path)).take(MAX_CREATE_ACTIONS) {
        if out.iter().any(|a| a.changes.iter().any(|c| matches!(c, Change::Create { path, .. } if path == p))) {
            continue;
        }
        out.push(Action {
            title: format!("Create view {}", ctx.rel(p)),
            kind: ActionKind::QuickFix,
            changes: vec![Change::Create { path: p.clone(), content: content.clone() }],
            command: None,
            fixes: Some(DIAG_VIEW_NOT_FOUND),
        });
    }
}

/// Quick fix: create a missing view file (in each candidate view path).
pub fn actions(ctx: &Ctx, start: usize, end: usize) -> Vec<Action> {
    let mut out = vec![];
    for (lit, base, call, _) in view_strings(ctx) {
        if lit.node.end_byte() < start || lit.node.start_byte() > end {
            continue;
        }
        let Some(name) = lit.value.as_deref() else { continue };
        create_actions(ctx, &resolve_all(ctx, &base, name), call, &mut out);
    }
    for e in view_exprs(ctx) {
        if e.node.end_byte() < start || e.node.start_byte() > end || e.names.incomplete {
            continue;
        }
        create_actions(ctx, &resolve_names(ctx, &e.base, &e.names.values), Some(e.call), &mut out);
    }
    if is_view_file(ctx) {
        if let Some(a) = add_var_tags_action(ctx) {
            out.push(a);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Variables passed to the current view

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// A render call in some file and the view file it renders.
struct Caller {
    path: PathBuf,
    src: String,
}

/// Files that may render the current view: the controller of its folder,
/// sibling views (partials) and widgets next to a `widgets/views` folder.
fn caller_files(view: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let Some(views_root) = view_root_of(view) else { return out };
    let Some(dir) = view.parent() else { return out };
    if let Ok(rel) = dir.strip_prefix(&views_root) {
        let parts: Vec<String> = rel.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        if let (Some(base), Some((id, sub))) = (views_root.parent(), parts.split_last()) {
            let class = id.split('-').map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
            });
            let class: String = class.collect::<Vec<_>>().join("");
            let mut p = base.join("controllers");
            for s in sub {
                p = p.join(s);
            }
            out.push(p.join(format!("{class}Controller.php")));
        }
        if let Some(base) = views_root.parent() {
            if base.file_name().map(|n| n == "widgets").unwrap_or(false) {
                if let Ok(rd) = std::fs::read_dir(base) {
                    out.extend(
                        rd.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "php").unwrap_or(false)),
                    );
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        out.extend(
            rd.flatten().map(|e| e.path()).filter(|p| p != view && p.extension().map(|x| x == "php").unwrap_or(false)),
        );
    }
    out.retain(|p| p.is_file());
    out.sort();
    out.dedup();
    out
}

/// Runs `f` for every render call (in the callers) that renders `view`.
fn for_each_render_of(ctx: &Ctx, view: &Path, mut f: impl FnMut(&Ctx, Option<Node>)) {
    let depth = DEPTH.with(|d| d.get());
    if depth >= 3 {
        return;
    }
    DEPTH.with(|d| d.set(depth + 1));
    let stem = view.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    for file in caller_files(view) {
        let Ok(src) = std::fs::read_to_string(&file) else { continue };
        if !src.contains(&stem) {
            continue;
        }
        let caller = Caller { path: file, src };
        let Some(tree) = php::parse(&caller.src) else { continue };
        let other = Ctx {
            ws: ctx.ws,
            root: ctx.root,
            apps: ctx.apps.clone(),
            index: ctx.index,
            path: caller.path.clone(),
            src: &caller.src,
            tree: &tree,
            scope: NameScope::from_tree(tree.root_node(), &caller.src),
            settings: ctx.settings,
        };
        for node in syntax::strings_in(tree.root_node()) {
            let Some(lit) = syntax::lit_of(node, &caller.src) else { continue };
            if lit.value.as_deref().map(|v| !v.contains(&stem)).unwrap_or(true) {
                continue;
            }
            let sc = syntax::context_of(lit, &caller.src, &other.scope);
            let Some((base, call)) = detect_with_call(&other, &sc) else { continue };
            let Some(name) = sc.lit.value.as_deref() else { continue };
            if !resolve_all(&other, &base, name).iter().any(|p| p == view) {
                continue;
            }
            f(&other, call.and_then(params_of_call));
        }
    }
    DEPTH.with(|d| d.set(depth));
}

/// Variable names (and types, when known) the callers pass to this view.
pub fn view_vars(ctx: &Ctx) -> BTreeMap<String, Option<Ty>> {
    let mut out: BTreeMap<String, Option<Ty>> = BTreeMap::new();
    let path = ctx.path.clone();
    for_each_render_of(ctx, &path, |other, params| {
        let Some(arr) = params.filter(|p| p.kind() == "array_creation_expression") else { return };
        for el in php::named_children(arr) {
            let kids = php::named_children(el);
            if kids.len() < 2 {
                continue;
            }
            let Some(key) = php::string_value(kids[0], other.src) else { continue };
            let ty = infer::type_of(other, kids[1]);
            let slot = out.entry(key).or_insert(None);
            if slot.is_none() {
                *slot = ty;
            }
        }
    });
    out
}

/// Type of a view variable, from what the callers pass.
pub fn view_var_type(ctx: &Ctx, name: &str) -> Option<Ty> {
    view_vars(ctx).remove(name).flatten()
}

fn add_var_tags_action(ctx: &Ctx) -> Option<Action> {
    let vars = view_vars(ctx);
    let existing = ctx.src.to_string();
    let mut lines = String::new();
    if !existing.contains("$this */") && !existing.contains("@var yii\\web\\View $this") {
        lines.push_str("/** @var yii\\web\\View $this */\n");
    }
    for (name, ty) in &vars {
        if name == "this" || existing.contains(&format!("${name} */")) || existing.contains(&format!("${name}\n")) {
            continue;
        }
        let t = ty
            .as_ref()
            .map(|t| format!("\\{}{}", t.class, if t.many { "[]" } else { "" }))
            .unwrap_or_else(|| "mixed".into());
        lines.push_str(&format!("/** @var {t} ${name} */\n"));
    }
    if lines.is_empty() || vars.is_empty() {
        return None;
    }
    // Insert after the opening `<?php` line.
    let open = ctx.src.find("<?php")?;
    let line_end = ctx.src[open..].find('\n').map(|i| open + i + 1).unwrap_or(ctx.src.len());
    let at: Span = span_at(ctx.src, line_end, line_end);
    Some(Action {
        title: "Add @var tags for the view's variables".into(),
        kind: ActionKind::Refactor,
        changes: vec![Change::Insert { path: ctx.path.clone(), at, text: format!("\n{lines}") }],
        command: None,
        fixes: None,
    })
}

/// Is `sc` a layout name: `$this->layout = 'x'` or `public $layout = 'x'` in a controller?
pub fn detect_layout(ctx: &Ctx, sc: &StringContext) -> Option<ViewBase> {
    if !sc.slots.is_empty() {
        return None;
    }
    let in_controller = |n: Node| -> Option<(PathBuf, PathBuf)> {
        let class_node = syntax::enclosing_class(n)?;
        let fqcn = syntax::class_fqcn(class_node, ctx.src, &ctx.scope)?;
        let short = fqcn.rsplit('\\').next()?.to_string();
        controller_view_dirs(&ctx.path, &short)
    };
    let module_views = match &sc.place {
        Place::Assign { left } if php::text(*left, ctx.src) == "$this->layout" => in_controller(*left)?.1,
        Place::PropertyDefault { property, .. } if property == "layout" => in_controller(sc.lit.node)?.1,
        // `$this->layout = $x ? 'a' : 'b'`: each branch is a layout name.
        Place::Other => {
            let top = transparent_top(sc.lit.node);
            let assign = top.parent().filter(|p| p.kind() == "assignment_expression")?;
            let left = assign.child_by_field_name("left")?;
            if top.id() == left.id() || php::text(left, ctx.src) != "$this->layout" {
                return None;
            }
            in_controller(left)?.1
        }
        _ => return None,
    };
    let app_dir = app_view_path(ctx).map(|d| d.join("layouts"));
    Some(ViewBase {
        dirs: vec![module_views.join("layouts")],
        module_dir: app_dir.clone(),
        app_dir,
        file_only: false,
        confident: false,
    })
}
