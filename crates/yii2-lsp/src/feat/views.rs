//! View names: `$this->render('view')` in controllers, views and widgets,
//! layouts, and mailer views. Completion, go to definition, document links,
//! a diagnostic for a missing view file and a code action that creates it.
//! Also the variables a controller passes to a view (for `@var` tags).

use crate::engine::{Action, ActionKind, Change, Ctx, Diag, Item, Link, Target};
use crate::feat::aliases;
use crate::feat::infer::{self, Ty};
use crate::php::{self, NameScope};
use crate::schema::camel2id;
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext, StringLit};
use crate::text::{span_at, Span};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tree_sitter::Node;

const RENDER_METHODS: &[&str] = &["render", "renderpartial", "renderajax", "renderfile", "rendercontent"];

/// How a view name is resolved at one place.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewBase {
    /// Directory for relative names (`'index'`).
    pub dir: Option<PathBuf>,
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
fn view_root_of(path: &Path) -> Option<PathBuf> {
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

fn class_overrides(ctx: &Ctx, class: &str, method: &str, prop: &str) -> bool {
    ctx.index
        .hierarchy(class)
        .iter()
        .filter(|c| !c.vendor)
        .any(|c| c.method(method).is_some() || c.prop(prop).map(|p| p.default.is_some()).unwrap_or(false))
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
            let custom = class_overrides(ctx, &fqcn, "getViewPath", "viewPath");
            return Some(ViewBase {
                confident: !custom && !theme && module_dir.is_dir(),
                dir: (!custom).then_some(dir),
                module_dir: Some(module_dir),
                app_dir,
                file_only: false,
            });
        }
        if is_widget {
            let custom = class_overrides(ctx, &fqcn, "getViewPath", "viewPath");
            let dir = ctx.path.parent()?.join("views");
            return Some(ViewBase {
                confident: !custom && !theme && dir.is_dir(),
                dir: (!custom).then_some(dir),
                module_dir: None,
                app_dir,
                file_only: false,
            });
        }
        return None;
    }
    if is_view_file(ctx) {
        let module_dir = view_root_of(&ctx.path);
        return Some(ViewBase {
            confident: !theme,
            dir: ctx.path.parent().map(Path::to_path_buf),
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

/// Recognises a view-name string and how to resolve it.
pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<ViewBase> {
    let call = sc.call()?;
    let name = call.name.to_ascii_lowercase();
    let first_arg = sc.is_direct_arg(0) || (sc.slots.is_empty() && call.arg_name.as_deref() == Some("view"));
    if call.kind == CallKind::Method && name == "compose" {
        // Mailer views: compose('view') or compose(['html' => 'a', 'text' => 'b']).
        let ok_arg = first_arg
            || (call.arg_index == 0
                && sc.slots.len() == 1
                && !sc.slots[0].is_key
                && matches!(sc.slots[0].key.as_deref(), Some("html" | "text")));
        let recv = call.receiver_node?;
        let is_mailer = syntax::is_component_receiver(recv, ctx.src, &ctx.scope, "mailer")
            || infer::type_of(ctx, recv).map(|t| ctx.index.is_a(&t.class, "yii\\mail\\BaseMailer")).unwrap_or(false);
        if ok_arg && is_mailer {
            let dir = mailer_view_path(ctx);
            return Some(ViewBase {
                confident: dir.as_ref().map(|d| d.is_dir()).unwrap_or(false),
                dir,
                module_dir: None,
                app_dir: app_view_path(ctx),
                file_only: false,
            });
        }
        return None;
    }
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
        ViewBase { dir: None, module_dir: None, app_dir: app_view_path(ctx), file_only: false, confident: false }
    } else {
        return None;
    };
    if file_only {
        base.file_only = true;
        base.dir = None;
    }
    Some(base)
}

/// Resolves a view name (`index`, `/site/x`, `//layouts/main`, `@app/x`).
pub fn resolve(ctx: &Ctx, base: &ViewBase, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('$') || name.contains('{') {
        return None;
    }
    let p = if name.starts_with('@') {
        ctx.resolve_alias(name)?
    } else if base.file_only {
        let p = PathBuf::from(name);
        if !p.is_absolute() {
            return None;
        }
        p
    } else if let Some(rest) = name.strip_prefix("//") {
        base.app_dir.as_ref()?.join(rest)
    } else if let Some(rest) = name.strip_prefix('/') {
        base.module_dir.as_ref().or(base.app_dir.as_ref())?.join(rest)
    } else {
        base.dir.as_ref()?.join(name)
    };
    let p = if p.extension().is_none() { p.with_extension("php") } else { p };
    Some(crate::eval::normalize(&p))
}

pub fn complete(ctx: &Ctx, sc: &StringContext, base: &ViewBase) -> Vec<Item> {
    let lit = &sc.lit;
    if lit.prefix.starts_with('@') {
        return aliases::complete(ctx, lit, true);
    }
    if base.file_only {
        return vec![];
    }
    let (dir_text, _) = match lit.prefix.rfind('/') {
        Some(i) => (&lit.prefix[..=i], ()),
        None => ("", ()),
    };
    let dir = if let Some(rest) = dir_text.strip_prefix("//") {
        base.app_dir.as_ref().map(|d| d.join(rest))
    } else if let Some(rest) = dir_text.strip_prefix('/') {
        base.module_dir.as_ref().or(base.app_dir.as_ref()).map(|d| d.join(rest))
    } else {
        base.dir.as_ref().map(|d| d.join(dir_text))
    };
    let Some(dir) = dir else { return vec![] };
    let (s, e) = aliases::segment(lit, ctx.src);
    aliases::path_items(ctx, &dir, s, e, false, "view")
}

pub fn definition(ctx: &Ctx, sc: &StringContext, base: &ViewBase) -> Vec<Target> {
    let Some(name) = sc.lit.value.as_deref() else { return vec![] };
    match resolve(ctx, base, name) {
        Some(p) if p.is_file() => vec![Target::file(p)],
        _ => vec![],
    }
}

pub fn hover(ctx: &Ctx, sc: &StringContext, base: &ViewBase) -> Option<String> {
    let name = sc.lit.value.as_deref()?;
    let p = resolve(ctx, base, name)?;
    let state = if p.is_file() { "" } else { " (does not exist)" };
    Some(format!("**Yii view** `{}`{state}", ctx.rel(&p)))
}

/// Every view-name string in the file, with its base.
fn view_strings<'t>(ctx: &'t Ctx) -> Vec<(StringLit<'t>, ViewBase)> {
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        if let Some(base) = detect(ctx, &sc) {
            out.push((sc.lit, base));
        }
    }
    out
}

pub fn links(ctx: &Ctx) -> Vec<Link> {
    let mut out = vec![];
    for (lit, base) in view_strings(ctx) {
        let Some(name) = lit.value.as_deref() else { continue };
        if name.starts_with('@') {
            continue; // the alias feature links these
        }
        if let Some(p) = resolve(ctx, &base, name) {
            if p.is_file() {
                out.push(Link {
                    span: span_at(ctx.src, lit.content_start, lit.content_end),
                    tooltip: ctx.rel(&p),
                    target: Target::file(p),
                });
            }
        }
    }
    out
}

pub const DIAG_VIEW_NOT_FOUND: &str = "view-not-found";

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_VIEW_NOT_FOUND, Some(Severity::Warning)) else { return vec![] };
    let mut out = vec![];
    for (lit, base) in view_strings(ctx) {
        if !base.confident {
            continue;
        }
        let Some(name) = lit.value.as_deref() else { continue };
        let Some(p) = resolve(ctx, &base, name) else { continue };
        if !p.is_file() && p.parent().map(|d| d.starts_with(&ctx.root.path)).unwrap_or(false) {
            out.push(Diag {
                span: span_at(ctx.src, lit.content_start, lit.content_end),
                code: DIAG_VIEW_NOT_FOUND,
                message: format!("View file not found: {}", ctx.rel(&p)),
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

/// Quick fix: create a missing view file.
pub fn actions(ctx: &Ctx, start: usize, end: usize) -> Vec<Action> {
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        if node.end_byte() < start || node.start_byte() > end {
            continue;
        }
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(base) = detect(ctx, &sc) else { continue };
        let Some(name) = sc.lit.value.as_deref() else { continue };
        let Some(p) = resolve(ctx, &base, name) else { continue };
        if p.exists() || !p.starts_with(&ctx.root.path) {
            continue;
        }
        let params = sc.call().and_then(|c| c.args.get(1).copied()).and_then(syntax::arg_value);
        let content = format!("<?php\n\n{}\n?>\n", var_lines(ctx, params));
        out.push(Action {
            title: format!("Create view {}", ctx.rel(&p)),
            kind: ActionKind::QuickFix,
            changes: vec![Change::Create { path: p, content }],
            command: None,
            fixes: Some(DIAG_VIEW_NOT_FOUND),
        });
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
            let Some(base) = detect(&other, &sc) else { continue };
            let Some(name) = sc.lit.value.as_deref() else { continue };
            if resolve(&other, &base, name).as_deref() != Some(view) {
                continue;
            }
            let params = sc.call().and_then(|c| c.args.get(1).copied()).and_then(syntax::arg_value);
            f(&other, params);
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
        _ => return None,
    };
    let app_dir = app_view_path(ctx).map(|d| d.join("layouts"));
    Some(ViewBase {
        dir: Some(module_views.join("layouts")),
        module_dir: app_dir.clone(),
        app_dir,
        file_only: false,
        confident: false,
    })
}
