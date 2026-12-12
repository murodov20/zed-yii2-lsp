//! Asset bundles: file paths in `$css` / `$js` (relative to `$sourcePath`
//! or `$basePath`), and bundle classes in `$depends`.

use crate::engine::{Ctx, Diag, Item, ItemKind, Link, Target};
use crate::eval::Value;
use crate::feat::aliases;
use crate::settings::Severity;
use crate::syntax::{self, Place, StringContext};
use crate::text::span_at;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub enum AssetRef {
    /// A css/js file; the folder it is relative to (if known).
    File {
        base: Option<PathBuf>,
    },
    Depends,
}

fn class_of(ctx: &Ctx, sc: &StringContext) -> Option<(String, String)> {
    let Place::PropertyDefault { property, class: Some(c) } = &sc.place else { return None };
    let class = syntax::class_fqcn(*c, ctx.src, &ctx.scope)?;
    ctx.index.is_a(&class, "yii\\web\\AssetBundle").then(|| (class, property.clone()))
}

fn base_dir(ctx: &Ctx, class: &str) -> Option<PathBuf> {
    let get = |name: &str| -> Option<String> {
        let (_, p) = ctx.index.find_prop(class, name)?;
        match p.default? {
            Value::Str(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    };
    let raw = get("sourcePath").or_else(|| get("basePath"))?;
    if raw.starts_with('@') {
        ctx.resolve_alias(&raw)
    } else {
        Some(PathBuf::from(raw))
    }
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<AssetRef> {
    if ctx.apps.is_empty() || sc.slots.is_empty() || sc.slots[0].is_key {
        return None;
    }
    let (class, property) = class_of(ctx, sc)?;
    // 'css/site.css' or ['js/a.js', 'position' => ...]
    let shape_ok = match sc.slots.len() {
        1 => sc.slots[0].key.is_none(),
        2 => sc.slots[0].key.is_none() && sc.slots[0].index == 0 && sc.slots[1].key.is_none(),
        _ => false,
    };
    if !shape_ok {
        return None;
    }
    match property.as_str() {
        "css" | "js" => Some(AssetRef::File { base: base_dir(ctx, &class) }),
        "depends" if sc.slots.len() == 1 => Some(AssetRef::Depends),
        _ => None,
    }
}

fn is_url(v: &str) -> bool {
    v.starts_with("//") || v.contains("://")
}

fn resolve_file(ctx: &Ctx, base: &Option<PathBuf>, v: &str) -> Option<PathBuf> {
    if is_url(v) {
        return None;
    }
    if v.starts_with('@') {
        return ctx.resolve_alias(v);
    }
    Some(base.as_ref()?.join(v.trim_start_matches('/')))
}

fn bundles(ctx: &Ctx) -> Vec<String> {
    let mut out: Vec<String> =
        ctx.index.subclasses_of("yii\\web\\AssetBundle").into_iter().map(|c| c.name.clone()).collect();
    for core in [
        "yii\\web\\YiiAsset",
        "yii\\web\\JqueryAsset",
        "yii\\widgets\\ActiveFormAsset",
        "yii\\validators\\ValidationAsset",
    ] {
        out.push(core.to_string());
    }
    out.sort();
    out.dedup();
    out
}

pub fn complete(ctx: &Ctx, sc: &StringContext, r: &AssetRef) -> Vec<Item> {
    match r {
        AssetRef::File { base } => {
            if sc.lit.prefix.starts_with('@') {
                return aliases::complete(ctx, &sc.lit, false);
            }
            let Some(base) = base else { return vec![] };
            let (s, e) = aliases::segment(&sc.lit, ctx.src);
            let dir = match sc.lit.prefix.rfind('/') {
                Some(i) => base.join(&sc.lit.prefix[..i]),
                None => base.clone(),
            };
            aliases::path_items(ctx, &dir, s, e, true, "")
        }
        AssetRef::Depends => {
            let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
            bundles(ctx).into_iter().map(|c| Item::new(c, ItemKind::Class, span).detail("asset bundle")).collect()
        }
    }
}

pub fn hover(ctx: &Ctx, sc: &StringContext, r: &AssetRef) -> Option<String> {
    let v = sc.lit.value.as_deref()?;
    match r {
        AssetRef::File { base } => {
            let p = resolve_file(ctx, base, v)?;
            let state = if p.is_file() { "" } else { " (not found)" };
            Some(format!("**Asset file** `{}`{state}", ctx.rel(&p)))
        }
        AssetRef::Depends => {
            let c = ctx.index.get(v)?;
            Some(format!("**Asset bundle** `\\{}`\n\n`{}`", c.name, ctx.rel(&c.file)))
        }
    }
}

pub fn definition(ctx: &Ctx, sc: &StringContext, r: &AssetRef) -> Vec<Target> {
    let Some(v) = sc.lit.value.as_deref() else { return vec![] };
    match r {
        AssetRef::File { base } => {
            resolve_file(ctx, base, v).filter(|p| p.is_file()).map(Target::file).into_iter().collect()
        }
        AssetRef::Depends => ctx.index.get(v).map(|c| Target::at(c.file.clone(), c.span)).into_iter().collect(),
    }
}

pub fn links(ctx: &Ctx) -> Vec<Link> {
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(AssetRef::File { base }) = detect(ctx, &sc) else { continue };
        let Some(v) = sc.lit.value.as_deref() else { continue };
        if v.starts_with('@') {
            continue; // aliases::links covers these
        }
        if let Some(p) = resolve_file(ctx, &base, v).filter(|p| p.is_file()) {
            out.push(Link {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                tooltip: ctx.rel(&p),
                target: Target::file(p),
            });
        }
    }
    out
}

pub const DIAG_ASSET_NOT_FOUND: &str = "asset-not-found";

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_ASSET_NOT_FOUND, Some(Severity::Warning)) else { return vec![] };
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(AssetRef::File { base }) = detect(ctx, &sc) else { continue };
        let Some(v) = sc.lit.value.as_deref() else { continue };
        if v.is_empty() || is_url(v) || v.contains('*') || v.contains('$') {
            continue;
        }
        // Only when the folder exists: built or published assets may be missing on purpose.
        let Some(p) = resolve_file(ctx, &base, v) else { continue };
        let folder_ok = if v.starts_with('@') {
            p.parent().map(|d| d.is_dir()).unwrap_or(false)
        } else {
            base.as_ref().map(|b| b.is_dir()).unwrap_or(false)
        };
        if folder_ok && !p.exists() {
            out.push(Diag {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                code: DIAG_ASSET_NOT_FOUND,
                message: format!("Asset file not found: {}", ctx.rel(&p)),
                severity: sev,
            });
        }
    }
    out
}
