//! Editor features. Each one answers only at Yii 2 specific spots and returns
//! nothing anywhere else, so it never duplicates the main PHP server.
//!
//! Phase 1: `Yii::$app->` component IDs (completion, hover, go to definition).

use crate::eval::Origin;
use crate::php::{self, NameScope};
use crate::project::{App, Component, ComponentSource, FileContext, STOCK_APP_PROPERTIES};
use crate::text::{span_at, Encoding, Span};
use std::collections::BTreeMap;
use std::path::Path;
use tree_sitter::Tree;

/// A `Yii::$app->name` access found in the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppMemberAccess {
    /// Byte range of the member name (empty when completing right after `->`).
    pub start: usize,
    pub end: usize,
    pub name: String,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Checks that the text ending at `arrow` (exclusive) is `Yii::$app` (or
/// `\Yii::$app`) and that `Yii` means the global class in this file.
/// Returns the byte offset where the `Yii` reference starts.
fn yii_app_before(src: &str, arrow: usize, scope: &NameScope) -> Option<usize> {
    let before = src.get(..arrow)?;
    let head = before.strip_suffix("Yii::$app")?;
    let (start, absolute) = match head.strip_suffix('\\') {
        Some(h) => (h.len(), true),
        None => (head.len(), false),
    };
    if let Some(&prev) = src.as_bytes().get(start.wrapping_sub(1)).filter(|_| start > 0) {
        if is_ident_byte(prev) || prev == b'\\' || prev == b'$' || prev == b'>' || prev == b':' {
            return None;
        }
    }
    if !absolute && !scope.yii_is_global() {
        return None;
    }
    Some(start)
}

/// True if `offset` is inside a comment, a string, or inline HTML.
fn in_comment_or_string(tree: &Tree, offset: usize) -> bool {
    let Some(mut node) = tree.root_node().descendant_for_byte_range(offset, offset) else {
        return false;
    };
    loop {
        if matches!(
            node.kind(),
            "comment" | "string" | "encapsed_string" | "heredoc" | "nowdoc" | "text" | "string_content"
        ) {
            return true;
        }
        match node.parent() {
            Some(p) => node = p,
            None => return false,
        }
    }
}

/// For completion: the cursor is right after `Yii::$app->` plus an optional
/// partial name.
pub fn completion_target(src: &str, tree: &Tree, offset: usize) -> Option<AppMemberAccess> {
    let bytes = src.as_bytes();
    if offset > src.len() {
        return None;
    }
    let mut start = offset;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let arrow = start.checked_sub(2)?;
    if src.get(arrow..start)? != "->" {
        return None;
    }
    let scope = NameScope::from_tree(tree.root_node(), src);
    let yii_start = yii_app_before(src, arrow, &scope)?;
    if in_comment_or_string(tree, yii_start) {
        return None;
    }
    let name = src.get(start..offset)?.to_string();
    if name.as_bytes().first().map(|b| b.is_ascii_digit()).unwrap_or(false) {
        return None;
    }
    Some(AppMemberAccess { start, end: offset, name })
}

/// For hover and definition: the cursor is on the name in `Yii::$app->name`
/// (not a method call).
pub fn access_at(src: &str, tree: &Tree, offset: usize) -> Option<AppMemberAccess> {
    let bytes = src.as_bytes();
    if offset > src.len() {
        return None;
    }
    let mut start = offset;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = offset;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    if start == end {
        return None;
    }
    let arrow = start.checked_sub(2)?;
    if src.get(arrow..start)? != "->" {
        return None;
    }
    // `Yii::$app->getDb()` is a method call, not a component.
    let after = src[end..].trim_start();
    if after.starts_with('(') {
        return None;
    }
    let scope = NameScope::from_tree(tree.root_node(), src);
    let yii_start = yii_app_before(src, arrow, &scope)?;
    if in_comment_or_string(tree, yii_start) {
        return None;
    }
    Some(AppMemberAccess { start, end, name: src[start..end].to_string() })
}

/// The component with `id` in each of the given applications.
pub fn components_by_app<'a>(apps: &[&'a App], id: &str) -> Vec<(&'a App, &'a Component)> {
    apps.iter().filter_map(|a| a.components.get(id).map(|c| (*a, c))).collect()
}

fn rel(path: &Path, root: Option<&Path>) -> String {
    root.and_then(|r| path.strip_prefix(r).ok()).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

fn class_label(c: &Component) -> String {
    match &c.class {
        Some(cls) => format!("\\{cls}"),
        None => "class unknown".into(),
    }
}

#[derive(Debug)]
pub struct CompletionCandidate {
    pub id: String,
    pub detail: String,
    pub documentation: String,
    pub span: Span,
}

/// Component IDs configured in the file's applications that generic PHP
/// servers can't know about.
pub fn complete(src: &str, tree: &Tree, offset: usize, ctx: &FileContext) -> Vec<CompletionCandidate> {
    if !ctx.version.allows_yii2() || ctx.apps.is_empty() {
        return vec![];
    }
    let Some(target) = completion_target(src, tree, offset) else { return vec![] };
    let root = ctx.root.map(|r| r.path.as_path());
    let mut ids: BTreeMap<&str, Vec<(&App, &Component)>> = BTreeMap::new();
    for app in &ctx.apps {
        for (id, c) in &app.components {
            if STOCK_APP_PROPERTIES.contains(&id.as_str()) || c.source == ComponentSource::Core {
                continue;
            }
            if !id.starts_with(&target.name) && !target.name.is_empty() {
                // Let the editor filter fuzzily, but drop clearly unrelated IDs
                // only when the prefix is long enough to be intentional.
                if target.name.len() >= 3 && !id.to_lowercase().contains(&target.name.to_lowercase()) {
                    continue;
                }
            }
            ids.entry(id.as_str()).or_default().push((*app, c));
        }
    }
    let span = span_at(src, target.start, target.end);
    ids.into_iter()
        .map(|(id, entries)| CompletionCandidate {
            id: id.to_string(),
            detail: summarize_classes(&entries),
            documentation: describe(id, &entries, ctx.apps.len(), root),
            span,
        })
        .collect()
}

fn summarize_classes(entries: &[(&App, &Component)]) -> String {
    let mut classes: Vec<String> = entries.iter().map(|(_, c)| class_label(c)).collect();
    classes.dedup();
    if classes.len() == 1 {
        classes.remove(0)
    } else {
        classes.join(" | ")
    }
}

/// Markdown shown in hover and in completion documentation.
pub fn describe(id: &str, entries: &[(&App, &Component)], app_count: usize, root: Option<&Path>) -> String {
    let mut out = format!("**Yii 2 component** `{id}`");
    let mut classes: Vec<(String, Vec<&str>)> = vec![];
    for (app, c) in entries {
        let label = class_label(c);
        match classes.iter_mut().find(|(l, _)| *l == label) {
            Some((_, apps)) => apps.push(&app.name),
            None => classes.push((label, vec![&app.name])),
        }
    }
    if classes.len() == 1 {
        out.push_str(&format!(": `{}`", classes[0].0));
    } else {
        out.push('\n');
        for (label, apps) in &classes {
            out.push_str(&format!("\n- `{label}` in {}", apps.join(", ")));
        }
    }
    let mut places: Vec<String> = vec![];
    for (_, c) in entries {
        if let Some(o) = &c.origin {
            let p = format!("`{}:{}`", rel(&o.file, root), o.span.start.line + 1);
            if !places.contains(&p) {
                places.push(p);
            }
        }
    }
    if !places.is_empty() {
        out.push_str(&format!("\n\nConfigured in {}", places.join(", ")));
    } else if entries.iter().all(|(_, c)| c.source == ComponentSource::Core) {
        out.push_str("\n\nCore component (not configured)");
    } else if entries.iter().any(|(_, c)| c.source == ComponentSource::Settings) {
        out.push_str("\n\nSet in `.yii2-lsp.json`");
    }
    if app_count > 1 && entries.len() < app_count {
        let names: Vec<&str> = entries.iter().map(|(a, _)| a.name.as_str()).collect();
        out.push_str(&format!("\n\nOnly in: {}", names.join(", ")));
    }
    if entries.iter().any(|(_, c)| c.conditional) {
        out.push_str("\n\nOnly when a condition in the config holds (for example `YII_ENV_DEV`).");
    }
    if let Some(identity) = entries.iter().find_map(|(_, c)| c.identity_class.as_deref()) {
        out.push_str(&format!("\n\nIdentity class: `\\{identity}`"));
    }
    out
}

/// Hover for `Yii::$app->id`. Silent for components that are only core
/// defaults: the main PHP server already shows their declared type.
pub fn hover(src: &str, tree: &Tree, offset: usize, ctx: &FileContext) -> Option<(String, Span)> {
    if !ctx.version.allows_yii2() || ctx.apps.is_empty() {
        return None;
    }
    let access = access_at(src, tree, offset)?;
    let entries = components_by_app(&ctx.apps, &access.name);
    if entries.is_empty() || entries.iter().all(|(_, c)| c.source == ComponentSource::Core) {
        return None;
    }
    let root = ctx.root.map(|r| r.path.as_path());
    Some((describe(&access.name, &entries, ctx.apps.len(), root), span_at(src, access.start, access.end)))
}

/// Go to the config entry of `Yii::$app->id`.
pub fn definition(src: &str, tree: &Tree, offset: usize, ctx: &FileContext) -> Vec<Origin> {
    if !ctx.version.allows_yii2() || ctx.apps.is_empty() {
        return vec![];
    }
    let Some(access) = access_at(src, tree, offset) else { return vec![] };
    let mut out: Vec<Origin> = vec![];
    for (_, c) in components_by_app(&ctx.apps, &access.name) {
        if let Some(o) = &c.origin {
            if !out.contains(o) {
                out.push(o.clone());
            }
        }
    }
    out
}

/// Parses `src` for feature requests.
pub fn parse(src: &str) -> Option<Tree> {
    php::parse(src)
}

/// Converts an origin into an LSP location.
pub fn location(o: &Origin, enc: Encoding) -> Option<lsp_types::Location> {
    Some(lsp_types::Location { uri: crate::uri::from_path(&o.file)?, range: o.span.to_lsp(enc) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(src_with_cursor: &str) -> Option<AppMemberAccess> {
        let offset = src_with_cursor.find('|').unwrap();
        let src = src_with_cursor.replace('|', "");
        let tree = php::parse(&src).unwrap();
        completion_target(&src, &tree, offset)
    }

    fn access(src_with_cursor: &str) -> Option<AppMemberAccess> {
        let offset = src_with_cursor.find('|').unwrap();
        let src = src_with_cursor.replace('|', "");
        let tree = php::parse(&src).unwrap();
        access_at(&src, &tree, offset)
    }

    #[test]
    fn completion_positions() {
        assert_eq!(target("<?php\n$x = Yii::$app->|").unwrap().name, "");
        assert_eq!(target("<?php\n$x = Yii::$app->ca|").unwrap().name, "ca");
        assert_eq!(target("<?php\n$x = \\Yii::$app->ca|;").unwrap().name, "ca");
        // namespaced file without `use Yii;`
        assert!(target("<?php\nnamespace app\\x;\n$x = Yii::$app->|").is_none());
        // namespaced file with `use Yii;`
        assert!(target("<?php\nnamespace app\\x;\nuse Yii;\n$x = Yii::$app->|").is_some());
        // absolute name always works
        assert!(target("<?php\nnamespace app\\x;\n$x = \\Yii::$app->|").is_some());
        // Yii 1 style
        assert!(target("<?php\n$x = Yii::app()->|").is_none());
        // other classes
        assert!(target("<?php\n$x = MyYii::$app->|").is_none());
        assert!(target("<?php\n$x = Foo\\Yii::$app->|").is_none());
        // inside a comment or string
        assert!(target("<?php\n// Yii::$app->|").is_none());
        assert!(target("<?php\n$s = 'Yii::$app->|';").is_none());
        // inline HTML outside PHP
        assert!(target("<p>Yii::$app->|</p>").is_none());
    }

    #[test]
    fn access_positions() {
        let a = access("<?php\n$x = Yii::$app->ca|che->get('a');").unwrap();
        assert_eq!(a.name, "cache");
        assert!(access("<?php\n$x = Yii::$app->get|Db();").is_none());
        assert!(access("<?php\n$x = $app->ca|che;").is_none());
    }
}
