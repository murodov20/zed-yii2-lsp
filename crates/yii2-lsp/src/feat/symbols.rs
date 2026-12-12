//! Workspace symbols for Yii objects that a PHP server does not know:
//! components, aliases, params, routes, tables from migrations and RBAC
//! items. Names carry a prefix (`component cache`, `route site/index`) so
//! they stand apart from PHP symbols in the same list.

use crate::engine::Target;
use crate::project::Workspace;
use lsp_types::SymbolKind;

pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub target: Target,
    pub container: String,
}

fn matches(name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    // Every query character in order (fuzzy, case-insensitive).
    let mut it = name.chars().flat_map(|c| c.to_lowercase());
    query.chars().flat_map(|c| c.to_lowercase()).filter(|c| !c.is_whitespace()).all(|q| it.any(|c| c == q))
}

pub fn symbols(ws: &Workspace, query: &str) -> Vec<Symbol> {
    let mut out = vec![];
    let mut push = |name: String, kind: SymbolKind, target: Option<Target>, container: String| {
        if let Some(target) = target {
            if matches(&name, query) && !out.iter().any(|s: &Symbol| s.name == name && s.target == target) {
                out.push(Symbol { name, kind, target, container });
            }
        }
    };
    for root in ws.roots.iter().filter(|r| r.enabled && r.versions.yii2) {
        for app in &root.apps {
            let container = format!("Yii 2 {}", app.name);
            for (id, c) in &app.components {
                push(
                    format!("component {id}"),
                    SymbolKind::PROPERTY,
                    c.origin.as_ref().map(Target::from),
                    container.clone(),
                );
            }
            for (k, a) in &app.aliases {
                push(
                    format!("alias {k}"),
                    SymbolKind::CONSTANT,
                    a.origin.as_ref().map(Target::from),
                    container.clone(),
                );
            }
            if let Some(params) = app.config.get("params").and_then(|e| e.value.as_array()) {
                for e in &params.entries {
                    if let Some(k) = e.key.as_str() {
                        push(
                            format!("param {k}"),
                            SymbolKind::KEY,
                            e.origin.as_ref().map(Target::from),
                            container.clone(),
                        );
                    }
                }
            }
            for r in super::routes::all_routes(root, app) {
                push(format!("route {}", r.route), SymbolKind::METHOD, Some(r.target.clone()), container.clone());
            }
        }
        for t in super::models::tables(root).values() {
            let target = t.file.clone().map(|f| Target { path: f, span: t.span });
            push(format!("table {}", t.name), SymbolKind::STRUCT, target, "Yii 2 migrations".into());
        }
        for (file, facts) in root.index.facts() {
            for (name, kind, span) in &facts.rbac {
                let label = match kind {
                    crate::index::RbacKind::Role => "role",
                    crate::index::RbacKind::Permission => "permission",
                    crate::index::RbacKind::Rule => "rule",
                };
                push(
                    format!("{label} {name}"),
                    SymbolKind::KEY,
                    Some(Target::at(file.clone(), *span)),
                    "Yii 2 RBAC".into(),
                );
            }
        }
    }
    out.truncate(500);
    out
}
