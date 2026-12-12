//! Routes: `Url::to(['post/view'])`, `$this->redirect([...])`, `Html::a()`,
//! menu `'url' => [...]`, URL rules, `errorAction`, and action IDs in
//! `AccessControl` / `VerbFilter` rules. The route table is built from the
//! controllers of each application and its modules.

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::eval::{PhpArray, Value};
use crate::feat::aliases;
use crate::index::ClassIndex;
use crate::project::{App, AppKind, Root};
use crate::schema::camel2id;
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::span_at;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct RouteInfo {
    /// `module/controller/action` without a leading slash.
    pub route: String,
    pub controller_class: String,
    /// Route prefix of the module (empty for the application).
    pub module: String,
    pub controller_id: String,
    pub action_id: String,
    pub target: Target,
    pub controller_file: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct RouteTable {
    pub routes: Vec<RouteInfo>,
    /// Controller unique IDs (`admin/post`).
    pub controllers: BTreeSet<String>,
    /// Module unique IDs (`admin`).
    pub modules: BTreeSet<String>,
    /// Some module or controller could not be read: never report unknown routes.
    pub incomplete: bool,
    /// Controllers whose actions we can't list fully (dynamic `actions()`).
    pub open_controllers: BTreeSet<String>,
}

fn studly_to_id(s: &str) -> String {
    camel2id(s, '-')
}

/// Directory of a namespace: via the `@alias` rule first, then composer.
fn namespace_dir(app: &App, index: &ClassIndex, ns: &str) -> Option<PathBuf> {
    let alias = format!("@{}", ns.trim_matches('\\').replace('\\', "/"));
    if let Some(p) = aliases::resolve(&[app], &alias) {
        if p.is_dir() {
            return Some(p);
        }
    }
    index.autoload.dirs_for_namespace(ns).into_iter().find(|d| d.is_dir())
}

fn controllers_in(dir: &Path, sub: &str, out: &mut Vec<(String, PathBuf)>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        if path.is_dir() {
            let next = if sub.is_empty() { name.clone() } else { format!("{sub}/{name}") };
            controllers_in(&path, &next, out, depth + 1);
        } else if let Some(stem) = name.strip_suffix("Controller.php") {
            if stem.is_empty() {
                continue;
            }
            let id = studly_to_id(stem);
            out.push((if sub.is_empty() { id } else { format!("{sub}/{id}") }, path));
        }
    }
}

fn class_of_config(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.trim_start_matches('\\').to_string()),
        Value::Array(a) => {
            a.get("class").and_then(|e| e.value.as_str()).map(|s| s.trim_start_matches('\\').to_string())
        }
        _ => None,
    }
}

fn add_controller(t: &mut RouteTable, index: &ClassIndex, module: &str, id: &str, class: &str, file: Option<PathBuf>) {
    let unique = if module.is_empty() { id.to_string() } else { format!("{module}/{id}") };
    t.controllers.insert(unique.clone());
    let Some(info) = index.get(class) else {
        t.incomplete = true;
        return;
    };
    let file = file.unwrap_or_else(|| info.file.clone());
    let mut seen = BTreeSet::new();
    for c in index.hierarchy(class) {
        for m in &c.methods {
            if m.is_static || m.visibility != crate::index::Visibility::Public {
                continue;
            }
            let Some(rest) = m.name.strip_prefix("action") else { continue };
            if rest.is_empty() || !rest.starts_with(|ch: char| ch.is_ascii_uppercase()) {
                continue;
            }
            let action = studly_to_id(rest);
            if seen.insert(action.clone()) {
                t.routes.push(RouteInfo {
                    route: format!("{unique}/{action}"),
                    controller_class: class.to_string(),
                    module: module.to_string(),
                    controller_id: id.to_string(),
                    action_id: action,
                    target: Target::at(c.file.clone(), m.span),
                    controller_file: file.clone(),
                });
            }
        }
        if let Some(actions) = c.method("actions") {
            match &actions.returns {
                Some(Value::Array(a)) => {
                    if a.partial {
                        t.open_controllers.insert(unique.clone());
                    }
                    for e in &a.entries {
                        let Some(k) = e.key.as_str() else { continue };
                        if seen.insert(k.to_string()) {
                            let target = e
                                .origin
                                .as_ref()
                                .map(Target::from)
                                .unwrap_or_else(|| Target::at(c.file.clone(), actions.span));
                            t.routes.push(RouteInfo {
                                route: format!("{unique}/{k}"),
                                controller_class: class.to_string(),
                                module: module.to_string(),
                                controller_id: id.to_string(),
                                action_id: k.to_string(),
                                target,
                                controller_file: file.clone(),
                            });
                        }
                    }
                }
                _ if !c.vendor => {
                    t.open_controllers.insert(unique.clone());
                }
                _ => {}
            }
        }
        if !c.vendor && c.method("createAction").is_some() {
            t.open_controllers.insert(unique.clone());
        }
    }
}

fn scan_module(
    t: &mut RouteTable,
    app: &App,
    index: &ClassIndex,
    prefix: &str,
    controller_ns: &str,
    config: Option<&PhpArray>,
    depth: usize,
) {
    if depth > 4 {
        return;
    }
    if !prefix.is_empty() {
        t.modules.insert(prefix.to_string());
    }
    match namespace_dir(app, index, controller_ns) {
        Some(dir) => {
            let mut found = vec![];
            controllers_in(&dir, "", &mut found, 0);
            for (id, file) in found {
                let class_name = index.classes_in_file(&file).into_iter().find(|c| c.name.ends_with("Controller"));
                let class = match class_name {
                    Some(c) => c.name.clone(),
                    None => {
                        let rel = id.split('/').map(|s| s.to_string()).collect::<Vec<_>>();
                        let short = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                        let mut ns = controller_ns.trim_matches('\\').to_string();
                        for part in &rel[..rel.len().saturating_sub(1)] {
                            ns.push('\\');
                            ns.push_str(part);
                        }
                        format!("{ns}\\{short}")
                    }
                };
                add_controller(t, index, prefix, &id, &class, Some(file));
            }
        }
        None if prefix.is_empty() => t.incomplete = true,
        None => {
            t.open_controllers.insert(prefix.to_string());
        }
    }
    let Some(config) = config else { return };
    if let Some(map) = config.get("controllerMap").and_then(|e| e.value.as_array()) {
        for e in &map.entries {
            let (Some(id), Some(class)) = (e.key.as_str(), class_of_config(&e.value)) else { continue };
            add_controller(t, index, prefix, id, &class, None);
        }
    }
    if let Some(mods) = config.get("modules").and_then(|e| e.value.as_array()) {
        for e in &mods.entries {
            let Some(id) = e.key.as_str() else { continue };
            let sub_prefix = if prefix.is_empty() { id.to_string() } else { format!("{prefix}/{id}") };
            let Some(class) = class_of_config(&e.value) else {
                // Unknown module: only its own routes are uncertain.
                t.modules.insert(sub_prefix.clone());
                t.open_controllers.insert(sub_prefix);
                continue;
            };
            let mod_config = e.value.as_array();
            let ns = mod_config
                .and_then(|c| c.get("controllerNamespace"))
                .and_then(|v| v.value.as_str())
                .map(String::from)
                .unwrap_or_else(|| {
                    let module_ns = class.rsplit_once('\\').map(|(n, _)| n).unwrap_or("");
                    let dir = if app.kind == AppKind::Console
                        && index
                            .get(&class)
                            .map(|m| m.file.parent().map(|p| p.join("commands").is_dir()).unwrap_or(false))
                            == Some(true)
                    {
                        "commands"
                    } else {
                        "controllers"
                    };
                    format!("{module_ns}\\{dir}")
                });
            if index.get(&class).is_none() {
                t.modules.insert(sub_prefix.clone());
                t.open_controllers.insert(sub_prefix);
                continue;
            }
            scan_module(t, app, index, &sub_prefix, &ns, mod_config, depth + 1);
        }
    }
}

/// All routes of an application.
pub fn table(root: &Root, app: &App) -> RouteTable {
    let mut t = RouteTable::default();
    let default_ns = if app.kind == AppKind::Console { "app\\commands" } else { "app\\controllers" };
    let ns = app.config.get("controllerNamespace").and_then(|e| e.value.as_str()).unwrap_or(default_ns).to_string();
    scan_module(&mut t, app, &root.index, "", &ns, Some(&app.config), 0);
    if app.kind == AppKind::Console {
        // Core console commands.
        for (id, class) in [
            ("asset", "yii\\console\\controllers\\AssetController"),
            ("cache", "yii\\console\\controllers\\CacheController"),
            ("fixture", "yii\\console\\controllers\\FixtureController"),
            ("help", "yii\\console\\controllers\\HelpController"),
            ("message", "yii\\console\\controllers\\MessageController"),
            ("migrate", "yii\\console\\controllers\\MigrateController"),
            ("serve", "yii\\console\\controllers\\ServeController"),
        ] {
            if !t.controllers.contains(id) {
                t.controllers.insert(id.to_string());
                if root.index.get(class).is_some() {
                    add_controller(&mut t, &root.index, "", id, class, None);
                }
            }
        }
    }
    t
}

pub fn all_routes(root: &Root, app: &App) -> Vec<RouteInfo> {
    table(root, app).routes
}

// ---------------------------------------------------------------------------
// Where routes are written

#[derive(Clone, Debug, PartialEq)]
pub enum RouteKind {
    /// A route (`post/view`, `/site/index`).
    Route,
    /// An action ID of the current controller (`'actions' => ['index']`).
    ActionId,
}

fn is_url_helper(class: Option<&str>) -> bool {
    class.map(|c| c.ends_with("Url") || c.ends_with("BaseUrl")).unwrap_or(false)
}

fn is_html_helper(class: Option<&str>) -> bool {
    class.map(|c| c.ends_with("Html") || c.ends_with("BaseHtml")).unwrap_or(false)
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<RouteKind> {
    if ctx.apps.is_empty() || sc.lit.value.as_deref().map(|v| v.contains("://") || v.starts_with('@')).unwrap_or(false)
    {
        return None;
    }
    let first_of_array = sc.slots.len() == 1 && sc.slots[0].index == 0 && sc.slots[0].key.is_none();
    // Keys of enclosing arrays (innermost first), ignoring the string's own slot.
    let outer_key = |i: usize| sc.slots.get(i).and_then(|s| if s.is_key { None } else { s.key.clone() });
    if let Place::Arg(call) = &sc.place {
        let name = call.name.to_ascii_lowercase();
        let arg = call.arg_index;
        let class = call.class.as_deref();
        let route_arg = match (call.kind.clone(), name.as_str()) {
            (CallKind::Static, "to") if is_url_helper(class) => Some((0, false)),
            (CallKind::Static, "toroute") if is_url_helper(class) => Some((0, true)),
            (CallKind::Static, "a") if is_html_helper(class) => Some((1, false)),
            (CallKind::Static, "beginform") if is_html_helper(class) => Some((0, false)),
            (CallKind::Method, "redirect") => Some((0, false)),
            (CallKind::Method, "createurl" | "createabsoluteurl") => Some((0, true)),
            (CallKind::Method, "runaction") => Some((0, true)),
            _ => None,
        };
        if let Some((want, string_ok)) = route_arg {
            if arg == want && (first_of_array || (string_ok && sc.slots.is_empty())) {
                return Some(RouteKind::Route);
            }
        }
    }
    // `'url' => ['post/view']`, `'loginUrl' => ['site/login']`, `'catchAll' => ['site/offline']`
    if first_of_array {
        if let Some(k) = sc.slots.get(1).and_then(|s| s.key.clone()) {
            if matches!(k.as_str(), "url" | "action" | "loginUrl" | "returnUrl" | "catchAll" | "redirectUrl") {
                return Some(RouteKind::Route);
            }
        }
    }
    if let Some(s) = sc.slots.first() {
        // `'errorAction' => 'site/error'`, `'defaultRoute' => 'site'`
        if !s.is_key && matches!(s.key.as_deref(), Some("errorAction" | "defaultRoute")) {
            return Some(RouteKind::Route);
        }
        // URL rules: `'rules' => ['posts' => 'post/index']` or `['pattern' => .., 'route' => ..]`
        if !s.is_key && s.key.is_some() && outer_key(1).as_deref() == Some("rules") && !sc.lit.prefix.contains('<') {
            return Some(RouteKind::Route);
        }
        if !s.is_key && s.key.as_deref() == Some("route") && outer_key(2).as_deref() == Some("rules") {
            return Some(RouteKind::Route);
        }
        // AccessControl / filters: 'actions' => ['index'], 'only' => [...], 'except' => [...]
        let in_behaviors = matches!(&sc.place, Place::Return { function: Some(f) }
            if syntax::function_name(*f, ctx.src) == Some("behaviors"));
        if in_behaviors {
            let parent_key = if s.is_key || s.key.is_none() { outer_key(1) } else { None };
            if matches!(parent_key.as_deref(), Some("actions" | "only" | "except")) {
                return Some(RouteKind::ActionId);
            }
        }
    }
    None
}

/// The controller the current file belongs to (its class, or the view folder).
fn current_controller<'a>(ctx: &Ctx, t: &'a RouteTable) -> Option<&'a RouteInfo> {
    if let Some(r) = t.routes.iter().find(|r| r.controller_file == ctx.path) {
        return Some(r);
    }
    let dir = ctx.path.parent()?;
    t.routes.iter().find(|r| {
        let base = r.controller_file.ancestors().find(|a| a.file_name().map(|n| n == "controllers").unwrap_or(false));
        base.and_then(|b| b.parent()).map(|b| b.join("views").join(&r.controller_id) == dir).unwrap_or(false)
    })
}

/// The absolute route a written route means at this place.
fn absolute(route: &str, current: Option<&RouteInfo>) -> String {
    if let Some(abs) = route.strip_prefix('/') {
        return abs.to_string();
    }
    match current {
        Some(c) if !route.contains('/') => {
            let ctrl =
                if c.module.is_empty() { c.controller_id.clone() } else { format!("{}/{}", c.module, c.controller_id) };
            if route.is_empty() {
                format!("{ctrl}/{}", c.action_id)
            } else {
                format!("{ctrl}/{route}")
            }
        }
        Some(c) if !c.module.is_empty() => format!("{}/{route}", c.module),
        _ => route.to_string(),
    }
}

fn tables_for(ctx: &Ctx) -> Vec<(String, RouteTable)> {
    ctx.apps.iter().map(|a| (a.name.clone(), table(ctx.root, a))).collect()
}

pub fn complete(ctx: &Ctx, sc: &StringContext, kind: &RouteKind) -> Vec<Item> {
    let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
    let mut items: std::collections::BTreeMap<String, Item> = Default::default();
    for (app, t) in tables_for(ctx) {
        let current = current_controller(ctx, &t).cloned();
        for r in &t.routes {
            let doc = format!("`\\{}::action`… in `{app}`", r.controller_class);
            let same_controller = current
                .as_ref()
                .map(|c| c.controller_class == r.controller_class && c.module == r.module)
                .unwrap_or(false);
            if *kind == RouteKind::ActionId {
                if same_controller {
                    items.entry(r.action_id.clone()).or_insert_with(|| {
                        Item::new(r.action_id.clone(), ItemKind::Method, span).detail("action").doc(doc.clone())
                    });
                }
                continue;
            }
            let label = if sc.lit.prefix.starts_with('/') {
                format!("/{}", r.route)
            } else {
                match &current {
                    Some(c) if !c.module.is_empty() && r.module == c.module => {
                        r.route[c.module.len() + 1..].to_string()
                    }
                    Some(c) if !c.module.is_empty() => format!("/{}", r.route),
                    _ => r.route.clone(),
                }
            };
            if same_controller {
                items.entry(r.action_id.clone()).or_insert_with(|| {
                    Item::new(r.action_id.clone(), ItemKind::Method, span)
                        .detail("action of this controller")
                        .sort(format!("0{}", r.action_id))
                        .doc(doc.clone())
                });
            }
            items.entry(label.clone()).or_insert_with(|| {
                Item::new(label.clone(), ItemKind::Reference, span).detail("route").sort(format!("1{label}")).doc(doc)
            });
        }
    }
    items.into_values().collect()
}

fn find<'a>(ctx: &Ctx, tables: &'a [(String, RouteTable)], sc: &StringContext, kind: &RouteKind) -> Vec<&'a RouteInfo> {
    let Some(v) = sc.lit.value.as_deref() else { return vec![] };
    let mut out = vec![];
    for (_, t) in tables {
        let current = current_controller(ctx, t);
        let abs = match kind {
            RouteKind::ActionId => match current {
                Some(c) => absolute(v, Some(c)),
                None => continue,
            },
            RouteKind::Route => absolute(v, current),
        };
        out.extend(t.routes.iter().filter(|r| r.route == abs));
    }
    out
}

pub fn hover(ctx: &Ctx, sc: &StringContext, kind: &RouteKind) -> Option<String> {
    let tables = tables_for(ctx);
    let found = find(ctx, &tables, sc, kind);
    let r = found.first()?;
    Some(format!(
        "**Yii route** `{}`\n\n`\\{}` action `{}` (`{}:{}`)",
        r.route,
        r.controller_class,
        r.action_id,
        ctx.rel(&r.target.path),
        r.target.span.map(|s| s.start.line + 1).unwrap_or(1)
    ))
}

pub fn definition(ctx: &Ctx, sc: &StringContext, kind: &RouteKind) -> Vec<Target> {
    let tables = tables_for(ctx);
    let mut out: Vec<Target> = vec![];
    for r in find(ctx, &tables, sc, kind) {
        if !out.contains(&r.target) {
            out.push(r.target.clone());
        }
    }
    out
}

pub const DIAG_UNKNOWN_ROUTE: &str = "unknown-route";

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_UNKNOWN_ROUTE, Some(Severity::Warning)) else { return vec![] };
    if ctx.apps.is_empty() {
        return vec![];
    }
    let mut tables: Option<Vec<(String, RouteTable)>> = None;
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(kind) = detect(ctx, &sc) else { continue };
        let Some(v) = sc.lit.value.as_deref() else { continue };
        if v.is_empty() || v.contains('<') || v.contains('$') {
            continue;
        }
        let tables = tables.get_or_insert_with(|| tables_for(ctx));
        // Known in any of the file's applications: fine.
        let mut unknown_everywhere = true;
        for (_, t) in tables.iter() {
            if t.incomplete {
                unknown_everywhere = false;
                break;
            }
            let current = current_controller(ctx, t);
            if kind == RouteKind::ActionId && current.is_none() {
                unknown_everywhere = false;
                break;
            }
            let abs = absolute(v, current);
            let abs = abs.trim_end_matches('/');
            let ok = t.routes.iter().any(|r| r.route == abs)
                || t.controllers.contains(abs)
                || t.modules.contains(abs)
                || t.open_controllers.iter().any(|c| abs.starts_with(&format!("{c}/")));
            if ok {
                unknown_everywhere = false;
                break;
            }
        }
        if unknown_everywhere {
            let what = if kind == RouteKind::ActionId { "Action" } else { "Route" };
            out.push(Diag {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                code: DIAG_UNKNOWN_ROUTE,
                message: format!("{what} '{v}' does not match any controller action"),
                severity: sev,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_routes() {
        let c = RouteInfo {
            route: "admin/post/index".into(),
            controller_class: "X".into(),
            module: "admin".into(),
            controller_id: "post".into(),
            action_id: "index".into(),
            target: Target::file("/x"),
            controller_file: PathBuf::from("/x"),
        };
        assert_eq!(absolute("view", Some(&c)), "admin/post/view");
        assert_eq!(absolute("user/view", Some(&c)), "admin/user/view");
        assert_eq!(absolute("/site/index", Some(&c)), "site/index");
        assert_eq!(absolute("site/index", None), "site/index");
        assert_eq!(studly_to_id("PostComment"), "post-comment");
    }
}
