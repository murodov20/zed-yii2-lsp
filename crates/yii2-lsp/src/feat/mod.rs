//! Feature dispatch: find out what the cursor is on and ask the one feature
//! that owns that kind of place.

pub mod aliases;
pub mod assets;
pub mod cands;
pub mod classes;
pub mod config_keys;
pub mod i18n;
pub mod infer;
pub mod models;
pub mod moves;
pub mod params;
pub mod rbac;
pub mod routes;
pub mod stubs;
pub mod symbols;
pub mod types;
pub mod view_context;
pub mod views;

pub use symbols::symbols;

use crate::engine::{Action, Ctx, Diag, Item, ItemKind, Link, Target};
use crate::syntax::{self, StringContext};
use crate::text::{span_at, Span};

/// What a string literal means in Yii terms.
enum Meaning {
    View(views::ViewBase),
    ViewParam,
    Param(params::ParamRef),
    Route(routes::RouteKind),
    T(i18n::TRef),
    Key(config_keys::KeyRef),
    Rbac(rbac::RbacRef),
    Asset(assets::AssetRef),
    ClassName,
    Attr(models::AttrRef),
    Alias,
}

fn meaning(ctx: &Ctx, sc: &StringContext) -> Option<Meaning> {
    if let Some(b) = views::detect(ctx, sc).or_else(|| views::detect_layout(ctx, sc)) {
        return Some(Meaning::View(b));
    }
    if view_context::detect_param(ctx, sc) {
        return Some(Meaning::ViewParam);
    }
    if let Some(r) = params::detect(ctx, sc) {
        return Some(Meaning::Param(r));
    }
    if let Some(r) = i18n::detect(ctx, sc) {
        return Some(Meaning::T(r));
    }
    if let Some(r) = rbac::detect(ctx, sc) {
        return Some(Meaning::Rbac(r));
    }
    if let Some(r) = assets::detect(ctx, sc) {
        return Some(Meaning::Asset(r));
    }
    if let Some(r) = routes::detect(ctx, sc) {
        return Some(Meaning::Route(r));
    }
    if let Some(r) = models::detect(ctx, sc) {
        return Some(Meaning::Attr(r));
    }
    if let Some(r) = config_keys::detect(ctx, sc) {
        return Some(Meaning::Key(r));
    }
    if classes::detect(ctx, sc) {
        return Some(Meaning::ClassName);
    }
    if sc.lit.prefix.starts_with('@') || sc.lit.value.as_deref().map(|v| v.starts_with('@')).unwrap_or(false) {
        return Some(Meaning::Alias);
    }
    None
}

pub fn complete(ctx: &Ctx, offset: usize) -> Vec<Item> {
    if let Some(sc) = syntax::string_context(ctx.tree, ctx.src, offset, &ctx.scope) {
        return match meaning(ctx, &sc) {
            Some(Meaning::View(b)) => views::complete(ctx, &sc, &b),
            Some(Meaning::ViewParam) => view_context::complete_param(ctx, &sc),
            Some(Meaning::Param(r)) => params::complete(ctx, &sc, &r),
            Some(Meaning::Route(r)) => routes::complete(ctx, &sc, &r),
            Some(Meaning::T(r)) => i18n::complete(ctx, &sc, &r),
            Some(Meaning::Key(r)) => config_keys::complete(ctx, &sc, &r),
            Some(Meaning::Rbac(r)) => rbac::complete(ctx, &sc, &r),
            Some(Meaning::Asset(r)) => assets::complete(ctx, &sc, &r),
            Some(Meaning::ClassName) => classes::complete(ctx, &sc),
            Some(Meaning::Attr(r)) => models::complete(ctx, &sc, &r),
            Some(Meaning::Alias) => aliases::complete(ctx, &sc.lit, false),
            None => vec![],
        };
    }
    let mut members = models::complete_member(ctx, offset);
    for item in view_context::complete_member(ctx, offset) {
        if !members.iter().any(|m| m.label == item.label) {
            members.push(item);
        }
    }
    if !members.is_empty() {
        return members;
    }
    let mut out: Vec<Item> = crate::features::complete(ctx.src, ctx.tree, offset, &ctx.apps)
        .into_iter()
        .map(|c| Item::new(c.id, ItemKind::Property, c.span).detail(c.detail).doc(c.documentation))
        .collect();
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out
}

fn string_span(ctx: &Ctx, sc: &StringContext) -> Span {
    span_at(ctx.src, sc.lit.content_start, sc.lit.content_end)
}

pub fn hover(ctx: &Ctx, offset: usize) -> Option<(String, Span)> {
    if let Some(sc) = syntax::string_context(ctx.tree, ctx.src, offset, &ctx.scope) {
        let Some(m) = meaning(ctx, &sc) else {
            // A part of a view name built from pieces: `render('a/' . $x)`.
            return views::expr_at(ctx, offset).and_then(|e| views::expr_hover(ctx, &e));
        };
        let md = match m {
            Meaning::View(b) => views::hover(ctx, &sc, &b),
            Meaning::ViewParam => view_context::hover_param(ctx, &sc),
            Meaning::Param(r) => params::hover(ctx, &sc, &r),
            Meaning::Route(r) => routes::hover(ctx, &sc, &r),
            Meaning::T(r) => i18n::hover(ctx, &sc, &r),
            Meaning::Key(r) => config_keys::hover(ctx, &sc, &r),
            Meaning::Rbac(r) => rbac::hover(ctx, &sc, &r),
            Meaning::Asset(r) => assets::hover(ctx, &sc, &r),
            Meaning::ClassName => classes::hover(ctx, &sc),
            Meaning::Attr(r) => models::hover(ctx, &sc, &r),
            Meaning::Alias => aliases::hover(ctx, &sc.lit),
        }?;
        return Some((md, string_span(ctx, &sc)));
    }
    if let Some(e) = views::expr_at(ctx, offset) {
        return views::expr_hover(ctx, &e);
    }
    if let Some(h) = models::hover_member(ctx, offset) {
        return Some(h);
    }
    if let Some(h) = types::hover(ctx, offset) {
        return Some(h);
    }
    if let Some(h) = view_context::hover(ctx, offset) {
        return Some(h);
    }
    crate::features::hover(ctx.src, ctx.tree, offset, &ctx.apps, Some(&ctx.root.path))
}

pub fn definition(ctx: &Ctx, offset: usize) -> Vec<Target> {
    if let Some(sc) = syntax::string_context(ctx.tree, ctx.src, offset, &ctx.scope) {
        return match meaning(ctx, &sc) {
            Some(Meaning::View(b)) => views::definition(ctx, &sc, &b),
            Some(Meaning::ViewParam) => vec![],
            Some(Meaning::Param(r)) => params::definition(ctx, &sc, &r),
            Some(Meaning::Route(r)) => routes::definition(ctx, &sc, &r),
            Some(Meaning::T(r)) => i18n::definition(ctx, &sc, &r),
            Some(Meaning::Key(r)) => config_keys::definition(ctx, &sc, &r),
            Some(Meaning::Rbac(r)) => rbac::definition(ctx, &sc, &r),
            Some(Meaning::Asset(r)) => assets::definition(ctx, &sc, &r),
            Some(Meaning::ClassName) => classes::definition(ctx, &sc),
            Some(Meaning::Attr(r)) => models::definition(ctx, &sc, &r),
            Some(Meaning::Alias) => aliases::definition(ctx, &sc.lit, offset),
            None => views::expr_at(ctx, offset).map(|e| views::expr_definition(ctx, &e)).unwrap_or_default(),
        };
    }
    if let Some(e) = views::expr_at(ctx, offset) {
        return views::expr_definition(ctx, &e);
    }
    let members = models::definition_member(ctx, offset);
    if !members.is_empty() {
        return members;
    }
    let members = view_context::definition(ctx, offset);
    if !members.is_empty() {
        return members;
    }
    crate::features::definition(ctx.src, ctx.tree, offset, &ctx.apps).iter().map(Target::from).collect()
}

pub fn links(ctx: &Ctx) -> Vec<Link> {
    let mut out = views::links(ctx);
    out.extend(aliases::links(ctx));
    out.extend(assets::links(ctx));
    out
}

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let mut out = views::diagnostics(ctx);
    out.extend(params::diagnostics(ctx));
    out.extend(routes::diagnostics(ctx));
    out.extend(i18n::diagnostics(ctx));
    out.extend(config_keys::diagnostics(ctx));
    out.extend(rbac::diagnostics(ctx));
    out.extend(assets::diagnostics(ctx));
    out.extend(classes::diagnostics(ctx));
    out.extend(models::diagnostics(ctx));
    out.extend(view_context::diagnostics(ctx));
    out
}

pub fn actions(ctx: &Ctx, start: usize, end: usize) -> Vec<Action> {
    let mut out = views::actions(ctx, start, end);
    out.extend(view_context::actions(ctx, start, end));
    out.extend(stubs::actions(ctx, start, end));
    out.extend(types::actions(ctx, start, end));
    out.extend(moves::actions(ctx, start, end));
    out
}
