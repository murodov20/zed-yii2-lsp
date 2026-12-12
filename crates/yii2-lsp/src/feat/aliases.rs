//! Path aliases: `'@app/views/site'`, `Yii::getAlias('@webroot')`, ...
//! Completion of alias names and of the files below them, hover with the
//! resolved path, go to definition and document links.

use crate::engine::{list_dir, Ctx, Item, ItemKind, Link, Target};
use crate::project::{Alias, App};
use crate::syntax::{self, StringLit};
use crate::text::span_at;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The alias (key and definition) that `s` starts with, longest match first.
pub fn lookup<'a>(apps: &[&'a App], s: &str) -> Option<(&'a str, &'a Alias)> {
    let mut best: Option<(&str, &Alias)> = None;
    for app in apps {
        for (k, a) in &app.aliases {
            let matches = s == k || (s.starts_with(k.as_str()) && s[k.len()..].starts_with('/'));
            if matches && best.map(|(b, _)| k.len() > b.len()).unwrap_or(true) {
                best = Some((k.as_str(), a));
            }
        }
    }
    best
}

/// Resolves `@alias/rest` to a path.
pub fn resolve(apps: &[&App], s: &str) -> Option<PathBuf> {
    if !s.starts_with('@') {
        return Some(PathBuf::from(s));
    }
    let (key, alias) = lookup(apps, s)?;
    let base = alias.value.as_deref()?;
    if base.starts_with('@') || base.contains("://") {
        return None;
    }
    let rest = &s[key.len()..];
    Some(crate::eval::normalize(&PathBuf::from(format!("{base}{rest}"))))
}

fn is_alias_text(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next() == Some('@') && chars.next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false)
}

/// All aliases of the file's applications (first definition wins).
fn all_aliases<'a>(apps: &[&'a App]) -> BTreeMap<&'a str, &'a Alias> {
    let mut out = BTreeMap::new();
    for app in apps {
        for (k, a) in &app.aliases {
            out.entry(k.as_str()).or_insert(a);
        }
    }
    out
}

/// Completion items for files and folders in `dir`, replacing the path
/// segment `seg_start..seg_end` of `lit`.
pub fn path_items(
    ctx: &Ctx,
    dir: &std::path::Path,
    seg_start: usize,
    seg_end: usize,
    with_ext: bool,
    detail: &str,
) -> Vec<Item> {
    let span = span_at(ctx.src, seg_start, seg_end);
    list_dir(dir, with_ext)
        .into_iter()
        .map(|(name, is_dir)| {
            if is_dir {
                let mut it =
                    Item::new(format!("{name}/"), ItemKind::Folder, span).detail(detail).sort(format!("1{name}"));
                it.retrigger = true;
                it
            } else {
                Item::new(name.clone(), ItemKind::File, span).detail(detail).sort(format!("0{name}"))
            }
        })
        .collect()
}

/// The segment of the string being typed: from after the last `/` before
/// the cursor to the next `/` (or the end of the string).
pub fn segment(lit: &StringLit, src: &str) -> (usize, usize) {
    let offset = lit.content_start + lit.prefix.len();
    let seg_start = lit.content_start + lit.prefix.rfind('/').map(|i| i + 1).unwrap_or(0);
    let rest = &src[offset..lit.content_end];
    let seg_end = offset + rest.find('/').unwrap_or(rest.len());
    (seg_start, seg_end)
}

pub fn complete(ctx: &Ctx, lit: &StringLit, view_like: bool) -> Vec<Item> {
    if !lit.prefix.starts_with('@') || ctx.apps.is_empty() {
        return vec![];
    }
    if let Some(slash) = lit.prefix.rfind('/') {
        let dir_text = &lit.prefix[..slash];
        let Some(dir) = resolve(&ctx.apps, dir_text) else { return vec![] };
        let (s, e) = segment(lit, ctx.src);
        return path_items(ctx, &dir, s, e, !view_like, "");
    }
    // Alias names.
    let rest = &ctx.src[lit.content_start..lit.content_end];
    let end = lit.content_start + rest.find('/').unwrap_or(rest.len());
    let span = span_at(ctx.src, lit.content_start, end);
    all_aliases(&ctx.apps)
        .into_iter()
        .map(|(k, a)| {
            Item::new(k, ItemKind::Folder, span)
                .detail(a.value.as_deref().map(|v| ctx.rel(std::path::Path::new(v))).unwrap_or_default())
                .doc(format!("Yii alias, from {}", a.source))
        })
        .collect()
}

fn alias_string(lit: &StringLit) -> Option<String> {
    let v = lit.value.clone()?;
    is_alias_text(&v).then_some(v)
}

pub fn hover(ctx: &Ctx, lit: &StringLit) -> Option<String> {
    let v = alias_string(lit)?;
    let (key, alias) = lookup(&ctx.apps, &v)?;
    let mut md = format!("**Yii alias** `{key}`");
    match resolve(&ctx.apps, &v) {
        Some(p) => md.push_str(&format!("\n\n`{v}` → `{}`", ctx.rel(&p))),
        None => {
            if let Some(val) = &alias.value {
                md.push_str(&format!(" = `{val}`"));
            }
        }
    }
    if let Some(o) = &alias.origin {
        md.push_str(&format!("\n\nDefined in `{}:{}`", ctx.rel(&o.file), o.span.start.line + 1));
    } else {
        md.push_str(&format!("\n\nSource: {}", alias.source));
    }
    Some(md)
}

pub fn definition(ctx: &Ctx, lit: &StringLit, offset: usize) -> Vec<Target> {
    let Some(v) = alias_string(lit) else { return vec![] };
    let Some((key, alias)) = lookup(&ctx.apps, &v) else { return vec![] };
    let in_key = offset <= lit.content_start + key.len();
    if !in_key {
        if let Some(p) = resolve(&ctx.apps, &v) {
            if p.is_file() {
                return vec![Target::file(p)];
            }
        }
    }
    alias.origin.iter().map(Target::from).collect()
}

/// Links for every `@alias/...` string that names an existing file.
pub fn links(ctx: &Ctx) -> Vec<Link> {
    if ctx.apps.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let Some(v) = alias_string(&lit) else { continue };
        let Some(p) = resolve(&ctx.apps, &v) else { continue };
        if p.is_file() {
            out.push(Link {
                span: span_at(ctx.src, lit.content_start, lit.content_end),
                tooltip: ctx.rel(&p),
                target: Target::file(p),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Alias, AppKind};

    fn app(aliases: &[(&str, &str)]) -> App {
        App {
            name: "web".into(),
            kind: AppKind::Web,
            class: "yii\\web\\Application".into(),
            discovered_by: "test".into(),
            entry: None,
            base_path: None,
            config_files: vec![],
            paths: vec![],
            components: Default::default(),
            aliases: aliases
                .iter()
                .map(|(k, v)| (k.to_string(), Alias { value: Some(v.to_string()), origin: None, source: "t".into() }))
                .collect(),
            missing_files: vec![],
            notes: vec![],
            config: Default::default(),
        }
    }

    #[test]
    fn longest_alias_wins() {
        let a = app(&[("@app", "/p"), ("@app/modules", "/m"), ("@web", "https://x")]);
        let apps = vec![&a];
        assert_eq!(resolve(&apps, "@app/views/x.php"), Some(PathBuf::from("/p/views/x.php")));
        assert_eq!(resolve(&apps, "@app/modules/admin"), Some(PathBuf::from("/m/admin")));
        assert_eq!(resolve(&apps, "@application"), None);
        assert_eq!(resolve(&apps, "@web/css"), None);
        assert!(!is_alias_text("@"));
        assert!(is_alias_text("@app"));
    }
}
