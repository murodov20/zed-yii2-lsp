//! Class names written as strings (`'class' => 'app\components\Foo'`,
//! `'identityClass' => '...'`, `Yii::createObject('...')`), and the files a
//! config `require`s. PHP servers treat these strings as plain text.

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::eval::{Evaluator, Value};
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::span_at;
use tree_sitter::Node;

const CLASS_KEYS: &[&str] = &["class", "__class", "identityClass", "modelClass", "viewClass", "dataProviderClass"];

pub fn detect(ctx: &Ctx, sc: &StringContext) -> bool {
    if ctx.apps.is_empty() {
        return false;
    }
    if let Some(s) = sc.slots.first() {
        return !s.is_key && s.key.as_deref().map(|k| CLASS_KEYS.contains(&k)).unwrap_or(false);
    }
    matches!(&sc.place, Place::Arg(call)
        if call.kind == CallKind::Static
            && call.arg_index == 0
            && call.name.eq_ignore_ascii_case("createObject")
            && call.class.as_deref().map(|c| c.ends_with("Yii")).unwrap_or(false))
}

fn name_of(sc: &StringContext) -> Option<String> {
    let v = sc.lit.value.as_deref()?.trim_start_matches('\\');
    // Single-quoted PHP strings may double the backslashes.
    Some(v.replace("\\\\", "\\"))
}

pub fn complete(ctx: &Ctx, sc: &StringContext) -> Vec<Item> {
    let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
    let typed = sc.lit.prefix.trim_start_matches('\\').replace("\\\\", "\\").to_ascii_lowercase();
    let mut out: Vec<Item> = ctx
        .index
        .user_classes()
        .into_iter()
        .filter(|c| {
            c.name.to_ascii_lowercase().starts_with(&typed) || c.short_name().to_ascii_lowercase().starts_with(&typed)
        })
        .map(|c| Item::new(c.name.clone(), ItemKind::Class, span).detail(ctx.rel(&c.file)).doc(c.summary.clone()))
        .collect();
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out.truncate(200);
    out
}

pub fn hover(ctx: &Ctx, sc: &StringContext) -> Option<String> {
    let c = ctx.index.get(&name_of(sc)?)?;
    let mut md = format!("**class** `\\{}`", c.name);
    if let Some(p) = &c.parent {
        md.push_str(&format!(" extends `\\{p}`"));
    }
    if !c.summary.is_empty() {
        md.push_str(&format!("\n\n{}", c.summary));
    }
    md.push_str(&format!("\n\n`{}`", ctx.rel(&c.file)));
    Some(md)
}

pub fn definition(ctx: &Ctx, sc: &StringContext) -> Vec<Target> {
    name_of(sc).and_then(|n| ctx.index.get(&n)).map(|c| Target::at(c.file.clone(), c.span)).into_iter().collect()
}

pub const DIAG_UNKNOWN_CLASS: &str = "unknown-class";
pub const DIAG_MISSING_CONFIG_FILE: &str = "missing-config-file";

fn include_nodes<'t>(node: Node<'t>, out: &mut Vec<Node<'t>>) {
    if matches!(
        node.kind(),
        "require_expression" | "require_once_expression" | "include_expression" | "include_once_expression"
    ) {
        out.push(node);
        return;
    }
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        include_nodes(ch, out);
    }
}

fn is_config_file(ctx: &Ctx) -> bool {
    ctx.apps
        .iter()
        .any(|a| a.config_files.iter().any(|f| f == &ctx.path) || a.entry.as_deref() == Some(ctx.path.as_path()))
}

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let mut out = vec![];
    if ctx.apps.is_empty() {
        return out;
    }
    if let Some(sev) = ctx.severity(DIAG_UNKNOWN_CLASS, Some(Severity::Warning)) {
        let classmap =
            std::fs::read_to_string(ctx.root.path.join("vendor/composer/autoload_classmap.php")).unwrap_or_default();
        for node in syntax::strings_in(ctx.tree.root_node()) {
            let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
            let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
            if !detect(ctx, &sc) {
                continue;
            }
            let Some(name) = name_of(&sc) else { continue };
            if name.is_empty()
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '\\' || c == '_')
                || !name.contains('\\')
                || !ctx.index.autoload.covers(&name)
                || ctx.index.exists(&name)
                || classmap.contains(&name.replace('\\', "\\\\"))
            {
                continue;
            }
            out.push(Diag {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                code: DIAG_UNKNOWN_CLASS,
                message: format!("Class '{name}' not found"),
                severity: sev,
            });
        }
    }
    if is_config_file(ctx) {
        let mut incs = vec![];
        include_nodes(ctx.tree.root_node(), &mut incs);
        for n in incs {
            let Some(arg) = n.named_child(0) else { continue };
            let mut ev = Evaluator::new(&ctx.root.path);
            let Value::Str(p) = ev.eval_node(&ctx.path, ctx.src, ctx.tree.root_node(), arg) else { continue };
            let path = std::path::PathBuf::from(&p);
            if !path.is_absolute() || path.exists() || crate::eval::is_vendor_path(&path) {
                continue;
            }
            // Guarded includes (`if (file_exists(...))`) are fine.
            let guarded = {
                let mut a = n.parent();
                let mut found = false;
                while let Some(x) = a {
                    if x.kind() == "if_statement" || x.kind() == "conditional_expression" {
                        found = crate::php::text(x, ctx.src).contains("exists");
                        break;
                    }
                    a = x.parent();
                }
                found
            };
            if guarded {
                continue;
            }
            let local = path.file_stem().map(|s| s.to_string_lossy().ends_with("-local")).unwrap_or(false);
            let (default, msg) = if local {
                (
                    Severity::Hint,
                    format!("{} does not exist yet (run `php init` for the advanced template)", ctx.rel(&path)),
                )
            } else {
                (Severity::Warning, format!("Included file not found: {}", ctx.rel(&path)))
            };
            let Some(sev) = ctx.severity(DIAG_MISSING_CONFIG_FILE, Some(default)) else { continue };
            out.push(Diag {
                span: span_at(ctx.src, arg.start_byte(), arg.end_byte()),
                code: DIAG_MISSING_CONFIG_FILE,
                message: msg,
                severity: sev,
            });
        }
    }
    out
}
