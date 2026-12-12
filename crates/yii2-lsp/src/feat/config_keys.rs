//! Keys of configuration arrays: `Alert::widget(['type' => ...])`,
//! `new Foo([...])`, `['class' => Foo::class, 'bar' => 1]` (components,
//! modules, behaviors, grid columns), component configs without a class
//! (core classes by id), the top level of an application config, and the
//! options of a validator in `rules()`. Yii sets these keys as properties,
//! so the names are public properties, `@property` tags and setters.

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::eval::{Evaluator, Value};
use crate::feat::models;
use crate::index::{ClassIndex, Visibility};
use crate::php;
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::span_at;
use tree_sitter::Node;

#[derive(Clone, Debug, PartialEq)]
pub struct KeyRef {
    pub class: String,
    /// We know where the class comes from for sure (diagnostics allowed).
    pub strict: bool,
}

/// The array literal `depth` levels up from the string (0: the array that
/// holds the string's element).
fn array_at<'t>(lit: Node<'t>, depth: usize) -> Option<Node<'t>> {
    let mut node = lit;
    let mut level = 0;
    loop {
        let el = node.parent()?;
        if el.kind() != "array_element_initializer" {
            return None;
        }
        let arr = el.parent()?;
        if arr.kind() != "array_creation_expression" {
            return None;
        }
        if level == depth {
            return Some(arr);
        }
        level += 1;
        node = arr;
    }
}

fn element_value<'t>(arr: Node<'t>, key: &str, src: &str) -> Option<Node<'t>> {
    for el in php::named_children(arr) {
        let kids = php::named_children(el);
        if kids.len() >= 2 && php::string_value(kids[0], src).as_deref() == Some(key) {
            return Some(kids[1]);
        }
    }
    None
}

/// The class named by an array's `class` / `__class` key.
fn class_key(ctx: &Ctx, arr: Node) -> Option<String> {
    let v = element_value(arr, "class", ctx.src).or_else(|| element_value(arr, "__class", ctx.src))?;
    let mut ev = Evaluator::new(&ctx.root.path);
    match ev.eval_node(&ctx.path, ctx.src, ctx.tree.root_node(), v) {
        Value::Str(s) if !s.is_empty() => Some(s.trim_start_matches('\\').to_string()),
        _ => None,
    }
}

fn resolve_static(ctx: &Ctx, call_node: Node, class: &str) -> Option<String> {
    match class.to_ascii_lowercase().as_str() {
        "self" | "static" => {
            let c = syntax::enclosing_class(call_node)?;
            syntax::class_fqcn(c, ctx.src, &ctx.scope)
        }
        _ => Some(class.to_string()),
    }
}

/// The config array position of `new X(...)`: the last constructor parameter
/// (Yii's `$config` convention), or 0 when the constructor is inherited.
fn config_arg_of_new(index: &ClassIndex, class: &str) -> Option<usize> {
    match index.find_method(class, "__construct") {
        Some((c, m)) if !c.vendor => {
            let last = m.params.last()?;
            (last.name.trim_start_matches('$') == "config").then(|| m.params.len() - 1)
        }
        _ => Some(0),
    }
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<KeyRef> {
    if ctx.apps.is_empty() || sc.slots.is_empty() || !sc.slots[0].is_key {
        return None;
    }
    let lit = sc.lit.node;
    let own = array_at(lit, 0)?;
    let index = ctx.index;
    let base_object = |c: &str| index.is_a(c, "yii\\base\\BaseObject") || index.is_a(c, "yii\\base\\Configurable");

    // ['class' => X, 'key' => ...]
    if let Some(class) = class_key(ctx, own) {
        if sc.lit.value.as_deref() == Some("class") {
            return None;
        }
        return Some(KeyRef { class, strict: true });
    }
    let n = sc.slots.len();
    match &sc.place {
        Place::Arg(call) if n == 1 => {
            let name = call.name.to_ascii_lowercase();
            match call.kind {
                // Alert::widget([...]), ActiveForm::begin([...])
                CallKind::Static if call.arg_index == 0 && matches!(name.as_str(), "widget" | "begin") => {
                    let class = resolve_static(ctx, call.node, call.class.as_deref()?)?;
                    if index.is_a(&class, "yii\\base\\Widget") {
                        return Some(KeyRef { class, strict: true });
                    }
                }
                CallKind::New => {
                    let class = call.class.clone()?;
                    if base_object(&class) && config_arg_of_new(index, &class) == Some(call.arg_index) {
                        return Some(KeyRef { class, strict: true });
                    }
                }
                _ => {}
            }
        }
        // rules(): ['email', 'string', 'max' => 255]
        Place::Return { function: Some(f) }
            if n == 2
                && syntax::function_name(*f, ctx.src).map(|s| s.eq_ignore_ascii_case("rules")).unwrap_or(false) =>
        {
            let validator = php::named_children(own)
                .get(1)
                .and_then(|el| php::named_children(*el).first().copied())
                .and_then(|v| php::string_value(v, ctx.src))?;
            if matches!(sc.lit.value.as_deref(), Some("on" | "except")) {
                return None;
            }
            let class = models::validator_class(&validator).map(String::from).or_else(|| {
                let c = ctx.scope.resolve_class(&validator);
                index.is_a(&c, "yii\\validators\\Validator").then_some(c)
            })?;
            return Some(KeyRef { class, strict: false });
        }
        _ => {}
    }
    // GridView columns without 'class': yii\grid\DataColumn
    if n == 3 && sc.slots[1].key.is_none() && sc.slots[2].key.as_deref() == Some("columns") {
        if let Place::Arg(call) = &sc.place {
            if let Some(c) = call.class.as_deref() {
                if index.is_a(c, "yii\\grid\\GridView") || c.ends_with("GridView") {
                    return Some(KeyRef { class: "yii\\grid\\DataColumn".into(), strict: false });
                }
            }
        }
    }
    // Application config files.
    let in_config = ctx.apps.iter().find(|a| a.config_files.iter().any(|f| f == &ctx.path))?;
    if n == 3 && sc.slots[2].key.as_deref() == Some("components") {
        let id = sc.slots[1].key.as_deref()?;
        let class = in_config.components.get(id).and_then(|c| c.class.clone())?;
        return Some(KeyRef { class, strict: false });
    }
    if n == 1 {
        let top = matches!(&sc.place, Place::Return { function: None })
            || matches!(&sc.place, Place::Assign { left } if php::text(*left, ctx.src) == "$config");
        if top && (element_value(own, "components", ctx.src).is_some() || element_value(own, "id", ctx.src).is_some()) {
            let class =
                if in_config.class.is_empty() { "yii\\base\\Application".to_string() } else { in_config.class.clone() };
            return Some(KeyRef { class, strict: false });
        }
    }
    None
}

/// A settable name of a class.
#[derive(Clone, Debug)]
pub struct Settable {
    pub name: String,
    pub ty: Option<String>,
    pub doc: String,
    pub target: Option<Target>,
    pub via: &'static str,
}

fn lcfirst(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_ascii_lowercase().to_string() + c.as_str()).unwrap_or_default()
}

pub fn settables(index: &ClassIndex, class: &str) -> Vec<Settable> {
    let mut out: Vec<Settable> = vec![];
    let mut push = |s: Settable| {
        if !out.iter().any(|o| o.name == s.name) {
            out.push(s);
        }
    };
    for c in index.hierarchy(class) {
        for p in &c.props {
            if p.visibility == Visibility::Public && !p.is_static {
                push(Settable {
                    name: p.name.clone(),
                    ty: p.ty.clone(),
                    doc: p.doc.clone(),
                    target: Some(Target::at(c.file.clone(), p.span)),
                    via: "property",
                });
            }
        }
        for m in &c.methods {
            let Some(rest) = m.name.strip_prefix("set") else { continue };
            if rest.is_empty() || !rest.starts_with(|ch: char| ch.is_ascii_uppercase()) {
                continue;
            }
            if m.visibility != Visibility::Public
                || m.is_static
                || m.params.is_empty()
                || m.params.iter().skip(1).any(|p| !p.has_default)
            {
                continue;
            }
            push(Settable {
                name: lcfirst(rest),
                ty: m.params[0].ty.clone(),
                doc: m.doc.clone(),
                target: Some(Target::at(c.file.clone(), m.span)),
                via: "setter",
            });
        }
        for d in &c.doc_props {
            if d.access != crate::doc::Access::Read {
                push(Settable {
                    name: d.name.clone(),
                    ty: d.ty.clone(),
                    doc: d.description.clone(),
                    target: Some(Target::at(c.file.clone(), c.span)),
                    via: "@property",
                });
            }
        }
    }
    out
}

fn is_component(index: &ClassIndex, class: &str) -> bool {
    index.is_a(class, "yii\\base\\Component")
}

pub fn complete(ctx: &Ctx, sc: &StringContext, r: &KeyRef) -> Vec<Item> {
    let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
    let mut items: Vec<Item> = settables(ctx.index, &r.class)
        .into_iter()
        .map(|s| {
            let kind = if s.via == "setter" { ItemKind::Method } else { ItemKind::Property };
            Item::new(s.name.clone(), kind, span).detail(s.ty.clone().unwrap_or_else(|| s.via.to_string())).doc(s.doc)
        })
        .collect();
    if is_component(ctx.index, &r.class) {
        items.push(Item::new("on ", ItemKind::Event, span).detail("attach an event handler").sort("~on"));
        items.push(Item::new("as ", ItemKind::Keyword, span).detail("attach a behavior").sort("~as"));
    }
    items
}

fn find(ctx: &Ctx, sc: &StringContext, r: &KeyRef) -> Option<Settable> {
    let v = sc.lit.value.as_deref()?;
    settables(ctx.index, &r.class).into_iter().find(|s| s.name == v)
}

pub fn hover(ctx: &Ctx, sc: &StringContext, r: &KeyRef) -> Option<String> {
    let s = find(ctx, sc, r)?;
    let mut md = format!("**{}** `{}` of `\\{}`", s.via, s.name, r.class);
    if let Some(t) = &s.ty {
        md.push_str(&format!(": `{t}`"));
    }
    if !s.doc.is_empty() {
        md.push_str(&format!("\n\n{}", s.doc));
    }
    Some(md)
}

pub fn definition(ctx: &Ctx, sc: &StringContext, r: &KeyRef) -> Vec<Target> {
    find(ctx, sc, r).and_then(|s| s.target).into_iter().collect()
}

pub const DIAG_UNKNOWN_PROPERTY: &str = "unknown-property";

/// The class handles unknown names itself (`__set`, behaviors).
fn dynamic(index: &ClassIndex, class: &str) -> bool {
    index.hierarchy(class).iter().any(|c| {
        let own = !c.name.eq_ignore_ascii_case("yii\\base\\BaseObject")
            && !c.name.eq_ignore_ascii_case("yii\\base\\Component");
        (own && (c.method("__set").is_some() || c.method("canSetProperty").is_some()))
            || (!c.vendor && c.method("behaviors").is_some())
    })
}

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_UNKNOWN_PROPERTY, Some(Severity::Warning)) else { return vec![] };
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(r) = detect(ctx, &sc) else { continue };
        if !r.strict {
            continue;
        }
        let Some(v) = sc.lit.value.as_deref() else { continue };
        if v.is_empty()
            || v.starts_with("on ")
            || v.starts_with("as ")
            || v == "__class"
            || v == "__construct()"
            || v.contains('$')
        {
            continue;
        }
        if !ctx.index.hierarchy_complete(&r.class) || dynamic(ctx.index, &r.class) {
            continue;
        }
        if settables(ctx.index, &r.class).iter().any(|s| s.name == v) {
            continue;
        }
        out.push(Diag {
            span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
            code: DIAG_UNKNOWN_PROPERTY,
            message: format!("{} has no settable property '{v}'", r.class),
            severity: sev,
        });
    }
    out
}
