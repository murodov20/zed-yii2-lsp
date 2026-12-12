//! RBAC item names: `Yii::$app->user->can('updatePost')`, `$auth->getRole('admin')`
//! and `'roles' => [...]` / `'permissions' => [...]` in access rules. Names
//! come from `createRole()` / `createPermission()` calls (migrations, console
//! commands) and PhpManager's `rbac/items.php`.

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::index::RbacKind;
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::{span_at, Span};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub struct RbacRef {
    /// `roles` lists also take `@` and `?`.
    pub in_roles: bool,
}

pub fn items(ctx: &Ctx) -> Vec<(String, RbacKind, PathBuf, Span)> {
    let mut out: Vec<(String, RbacKind, PathBuf, Span)> = vec![];
    for (path, facts) in ctx.index.facts() {
        for (name, kind, span) in facts.rbac {
            if !out.iter().any(|o| o.0 == name) {
                out.push((name, kind, path.clone(), span));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn auth_receiver(ctx: &Ctx, call: &syntax::Call) -> bool {
    let Some(r) = call.receiver_node else { return false };
    if syntax::is_component_receiver(r, ctx.src, &ctx.scope, "authManager") {
        return true;
    }
    let text = crate::php::text(r, ctx.src).to_ascii_lowercase();
    text.contains("auth")
}

fn user_receiver(ctx: &Ctx, call: &syntax::Call) -> bool {
    let Some(r) = call.receiver_node else { return false };
    if syntax::is_component_receiver(r, ctx.src, &ctx.scope, "user") {
        return true;
    }
    crate::feat::infer::type_of(ctx, r).map(|t| ctx.index.is_a(&t.class, "yii\\web\\User")).unwrap_or(false)
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<RbacRef> {
    if ctx.apps.is_empty() {
        return None;
    }
    match &sc.place {
        Place::Arg(call) if sc.slots.is_empty() && call.arg_index == 0 && call.kind == CallKind::Method => {
            let name = call.name.to_ascii_lowercase();
            match name.as_str() {
                "can" if user_receiver(ctx, call) => Some(RbacRef { in_roles: false }),
                "getrole" | "getpermission" | "getchildren" | "getuseridsbyrole" | "checkaccess"
                    if auth_receiver(ctx, call) && name != "checkaccess" =>
                {
                    Some(RbacRef { in_roles: false })
                }
                _ => None,
            }
        }
        Place::Return { function: Some(f) }
            if sc.slots.len() >= 2
                && !sc.slots[0].is_key
                && sc.slots[0].key.is_none()
                && matches!(sc.slots[1].key.as_deref(), Some("roles" | "permissions"))
                && syntax::function_name(*f, ctx.src).map(|n| n.eq_ignore_ascii_case("behaviors")).unwrap_or(false) =>
        {
            Some(RbacRef { in_roles: sc.slots[1].key.as_deref() == Some("roles") })
        }
        _ => None,
    }
}

fn kind_name(k: RbacKind) -> &'static str {
    match k {
        RbacKind::Role => "role",
        RbacKind::Permission => "permission",
        RbacKind::Rule => "rule",
    }
}

pub fn complete(ctx: &Ctx, sc: &StringContext, r: &RbacRef) -> Vec<Item> {
    let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
    let mut out: Vec<Item> = items(ctx)
        .into_iter()
        .filter(|i| i.1 != RbacKind::Rule)
        .map(|(n, k, p, _)| {
            Item::new(n, ItemKind::Constant, span).detail(format!("{} ({})", kind_name(k), ctx.rel(&p)))
        })
        .collect();
    if r.in_roles {
        out.push(Item::new("@", ItemKind::Keyword, span).detail("authenticated users"));
        out.push(Item::new("?", ItemKind::Keyword, span).detail("guests"));
    }
    out
}

pub fn hover(ctx: &Ctx, sc: &StringContext, _r: &RbacRef) -> Option<String> {
    let v = sc.lit.value.as_deref()?;
    match v {
        "@" => return Some("**Access rule**: authenticated users".into()),
        "?" => return Some("**Access rule**: guests".into()),
        _ => {}
    }
    let (n, k, p, _) = items(ctx).into_iter().find(|i| i.0 == v)?;
    Some(format!("**RBAC {}** `{n}`\n\nDefined in `{}`", kind_name(k), ctx.rel(&p)))
}

pub fn definition(ctx: &Ctx, sc: &StringContext, _r: &RbacRef) -> Vec<Target> {
    let Some(v) = sc.lit.value.as_deref() else { return vec![] };
    items(ctx).into_iter().filter(|i| i.0 == v).map(|(_, _, p, s)| Target::at(p, s)).collect()
}

pub const DIAG_UNKNOWN_RBAC: &str = "unknown-rbac-item";

/// Off by default: items often live only in the database.
pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_UNKNOWN_RBAC, None::<Severity>) else { return vec![] };
    let known = items(ctx);
    if known.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(r) = detect(ctx, &sc) else { continue };
        let Some(v) = sc.lit.value.as_deref() else { continue };
        if v.is_empty() || (r.in_roles && (v == "@" || v == "?")) || known.iter().any(|k| k.0 == v) {
            continue;
        }
        out.push(Diag {
            span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
            code: DIAG_UNKNOWN_RBAC,
            message: format!("No RBAC role or permission named '{v}' is created in this project"),
            severity: sev,
        });
    }
    out
}
