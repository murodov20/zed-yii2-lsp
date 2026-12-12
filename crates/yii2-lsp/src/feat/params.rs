//! Application params: `Yii::$app->params['adminEmail']` (also nested keys
//! and `ArrayHelper::getValue(Yii::$app->params, 'a.b')`). Completion of
//! keys, hover with the value and go to the definition in the config.

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::eval::{Entry, PhpArray, Value};
use crate::php;
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::span_at;
use tree_sitter::Node;

/// A params lookup: the keys before the string, and how the string is split.
#[derive(Clone, Debug, PartialEq)]
pub struct ParamRef {
    /// Keys from `params` down to the array that holds the string's key.
    pub path: Vec<String>,
    /// Dotted form (`ArrayHelper::getValue`): the string itself holds several keys.
    pub dotted: bool,
}

/// `Yii::$app->params` or `Yii::$app->params['a']['b']`: returns the keys.
fn params_path(node: Node, ctx: &Ctx) -> Option<Vec<String>> {
    if syntax::yii_app_member(node, ctx.src, &ctx.scope) == Some("params") {
        return Some(vec![]);
    }
    if node.kind() == "subscript_expression" {
        let kids = php::named_children(node);
        if kids.len() == 2 {
            let mut p = params_path(kids[0], ctx)?;
            p.push(php::string_value(kids[1], ctx.src)?);
            return Some(p);
        }
    }
    None
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<ParamRef> {
    if ctx.apps.is_empty() {
        return None;
    }
    match &sc.place {
        Place::Subscript { base } if sc.slots.is_empty() => {
            Some(ParamRef { path: params_path(*base, ctx)?, dotted: false })
        }
        Place::Arg(call)
            if sc.slots.is_empty()
                && call.kind == CallKind::Static
                && call.arg_index == 1
                && call.name.eq_ignore_ascii_case("getValue")
                && call.class.as_deref().map(|c| c.ends_with("ArrayHelper")).unwrap_or(false) =>
        {
            let first = call.args.first().copied().and_then(syntax::arg_value)?;
            Some(ParamRef { path: params_path(first, ctx)?, dotted: true })
        }
        _ => None,
    }
}

/// The params array of each app, descended along `path`.
fn level<'a>(ctx: &'a Ctx, path: &[String]) -> Vec<(&'a str, &'a PhpArray)> {
    let mut out = vec![];
    for app in &ctx.apps {
        let Some(mut cur) = app.config.get("params").and_then(|e| e.value.as_array()) else { continue };
        let mut ok = true;
        for k in path {
            match cur.get(k).and_then(|e| e.value.as_array()) {
                Some(a) => cur = a,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            out.push((app.name.as_str(), cur));
        }
    }
    out
}

pub fn preview(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Str(s) => {
            let short: String = s.chars().take(60).collect();
            format!("'{short}{}'", if s.chars().count() > 60 { "…" } else { "" })
        }
        Value::Array(a) => format!("array({})", a.entries.len()),
        Value::Object(c) => format!("new \\{c}"),
        Value::Closure(_) => "closure".into(),
        _ => "(not known statically)".into(),
    }
}

/// Splits the string for a dotted lookup: (extra path, key being typed).
fn split_dotted(r: &ParamRef, s: &str) -> (Vec<String>, String) {
    if !r.dotted {
        return (r.path.clone(), s.to_string());
    }
    let mut parts: Vec<String> = s.split('.').map(String::from).collect();
    let last = parts.pop().unwrap_or_default();
    let mut path = r.path.clone();
    path.extend(parts);
    (path, last)
}

pub fn complete(ctx: &Ctx, sc: &StringContext, r: &ParamRef) -> Vec<Item> {
    let (path, _) = split_dotted(r, &sc.lit.prefix);
    let seg_start = if r.dotted {
        sc.lit.content_start + sc.lit.prefix.rfind('.').map(|i| i + 1).unwrap_or(0)
    } else {
        sc.lit.content_start
    };
    let rest = &ctx.src[sc.lit.content_start + sc.lit.prefix.len()..sc.lit.content_end];
    let seg_end = sc.lit.content_start
        + sc.lit.prefix.len()
        + if r.dotted { rest.find('.').unwrap_or(rest.len()) } else { rest.len() };
    let span = span_at(ctx.src, seg_start, seg_end);
    let mut seen = std::collections::BTreeMap::<String, Item>::new();
    for (app, arr) in level(ctx, &path) {
        for e in &arr.entries {
            let Some(k) = e.key.as_str() else { continue };
            seen.entry(k.to_string()).or_insert_with(|| {
                Item::new(k, ItemKind::Value, span).detail(preview(&e.value)).doc(entry_doc(ctx, app, e))
            });
        }
    }
    seen.into_values().collect()
}

fn entry_doc(ctx: &Ctx, app: &str, e: &Entry) -> String {
    let mut s = format!("**Yii param** in `{app}`: `{}`", preview(&e.value));
    if let Some(o) = &e.origin {
        s.push_str(&format!("\n\nDefined in `{}:{}`", ctx.rel(&o.file), o.span.start.line + 1));
    }
    if e.conditional {
        s.push_str("\n\nOnly when a condition in the config holds.");
    }
    s
}

fn entries<'a>(ctx: &'a Ctx, sc: &StringContext, r: &ParamRef) -> Vec<(&'a str, &'a Entry)> {
    let Some(v) = sc.lit.value.as_deref() else { return vec![] };
    let (path, key) = split_dotted(r, v);
    level(ctx, &path).into_iter().filter_map(|(app, arr)| arr.get(&key).map(|e| (app, e))).collect()
}

pub fn hover(ctx: &Ctx, sc: &StringContext, r: &ParamRef) -> Option<String> {
    let found = entries(ctx, sc, r);
    if found.is_empty() {
        return None;
    }
    Some(found.iter().map(|(app, e)| entry_doc(ctx, app, e)).collect::<Vec<_>>().join("\n\n---\n\n"))
}

pub fn definition(ctx: &Ctx, sc: &StringContext, r: &ParamRef) -> Vec<Target> {
    let mut out: Vec<Target> = vec![];
    for (_, e) in entries(ctx, sc, r) {
        if let Some(o) = &e.origin {
            let t = Target::from(o);
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

pub const DIAG_UNKNOWN_PARAM: &str = "unknown-param";

/// Off by default: params can also be set at runtime.
pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_UNKNOWN_PARAM, None::<Severity>) else { return vec![] };
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(r) = detect(ctx, &sc) else { continue };
        let Some(v) = sc.lit.value.as_deref() else { continue };
        let (path, _) = split_dotted(&r, v);
        let levels = level(ctx, &path);
        if levels.is_empty() || levels.iter().any(|(_, a)| a.partial) {
            continue;
        }
        if entries(ctx, &sc, &r).is_empty() {
            out.push(Diag {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                code: DIAG_UNKNOWN_PARAM,
                message: format!("Param '{v}' is not set in the application config"),
                severity: sev,
            });
        }
    }
    out
}
