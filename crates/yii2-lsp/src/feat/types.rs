//! Types that only a Yii-aware server knows: what `Yii::createObject()`
//! creates, and which model an active query returns
//! (`Post::find()->...->one()` is `Post|null`, `->all()` is `Post[]`,
//! custom query classes and relations included).
//!
//! The main PHP server keeps member completion. This module adds a hover at
//! those calls and two code actions that write the type down where every
//! PHP server reads it: a `@var` tag on an assignment, and `@method` tags on
//! a custom query class.

use crate::engine::{Action, ActionKind, Change, Ctx};
use crate::feat::infer::{self, Ty};
use crate::php;
use crate::text::{span_at, Span};
use tree_sitter::Node;

const STATIC_FINDERS: &[&str] = &["find", "findone", "findall", "findbysql"];

/// The call node when `node` is the method name of a call.
fn call_of_name(node: Node) -> Option<Node> {
    let parent = node.parent()?;
    if !matches!(parent.kind(), "member_call_expression" | "nullsafe_member_call_expression" | "scoped_call_expression")
    {
        return None;
    }
    (parent.child_by_field_name("name")? == node).then_some(parent)
}

fn is_yii_class(ctx: &Ctx, node: Node) -> bool {
    ctx.scope.resolve_class(php::text(node, ctx.src)) == "Yii"
}

/// The Yii-specific type of a call, or `None` when the call is ordinary PHP
/// (then the main PHP server's answer is the only one).
pub fn call_type(ctx: &Ctx, call: Node) -> Option<Ty> {
    let name = php::text(call.child_by_field_name("name")?, ctx.src).to_ascii_lowercase();
    match call.kind() {
        "scoped_call_expression" => {
            let scope = call.child_by_field_name("scope")?;
            let yii = is_yii_class(ctx, scope);
            if yii && name == "createobject" {
                return infer::type_of(ctx, call);
            }
            if yii || !STATIC_FINDERS.contains(&name.as_str()) {
                return None;
            }
            let t = infer::type_of(ctx, call)?;
            crate::feat::models::is_active_record(ctx.index, &t.class).then_some(t)
        }
        _ => {
            let obj = call.child_by_field_name("object")?;
            if name == "get" {
                let container = obj.kind() == "scoped_property_access_expression"
                    && obj.child_by_field_name("scope").is_some_and(|s| is_yii_class(ctx, s))
                    && obj.child_by_field_name("name").is_some_and(|n| php::text(n, ctx.src) == "$container");
                return if container { infer::type_of(ctx, call) } else { None };
            }
            let recv = infer::type_of(ctx, obj)?;
            if recv.query {
                // `->one()`, `->all()`, and chain methods that keep the query.
                return infer::type_of(ctx, call);
            }
            if recv.many {
                return None;
            }
            // A relation getter: `$post->getComments()`.
            let (_, m) = ctx.index.find_method(&recv.class, &name)?;
            m.relation.as_ref()?;
            infer::type_of(ctx, call)
        }
    }
}

fn describe(t: &Ty, method: &str) -> String {
    let mut md = format!("**Yii 2** `{method}()` returns `{}`", t.display());
    if t.query {
        md.push_str(&format!(
            "\n\nAn active query for `\\{}`: `one()` gives `\\{}|null`, `all()` gives `\\{}[]`.",
            t.class, t.class, t.class
        ));
    }
    md
}

pub fn hover(ctx: &Ctx, offset: usize) -> Option<(String, Span)> {
    let node = ctx.tree.root_node().descendant_for_byte_range(offset, offset)?;
    if node.kind() != "name" {
        return None;
    }
    let call = call_of_name(node)?;
    let t = call_type(ctx, call)?;
    let method = php::text(node, ctx.src);
    Some((describe(&t, method), span_at(ctx.src, node.start_byte(), node.end_byte())))
}

/// The statement around `offset` when it is `$var = <yii call>;`.
fn assignment_at<'a>(ctx: &Ctx<'a>, offset: usize) -> Option<(Node<'a>, String, Ty)> {
    let mut node = ctx.tree.root_node().descendant_for_byte_range(offset, offset)?;
    loop {
        if node.kind() == "expression_statement" {
            break;
        }
        if matches!(node.kind(), "method_declaration" | "function_definition" | "class_declaration" | "program") {
            return None;
        }
        node = node.parent()?;
    }
    let assign = php::named_children(node).into_iter().next().filter(|n| n.kind() == "assignment_expression")?;
    let left = assign.child_by_field_name("left").filter(|l| l.kind() == "variable_name")?;
    let right = assign.child_by_field_name("right")?;
    if !matches!(right.kind(), "member_call_expression" | "nullsafe_member_call_expression" | "scoped_call_expression")
    {
        return None;
    }
    let name = php::text(left, ctx.src).trim_start_matches('$').to_string();
    let t = call_type(ctx, right)?;
    // Is there a `@var` for this variable right above already?
    let mut prev = node.prev_named_sibling();
    while let Some(p) = prev.filter(|p| p.kind() == "comment") {
        if php::text(p, ctx.src).contains(&format!("${name}")) {
            return None;
        }
        prev = p.prev_named_sibling();
    }
    Some((node, name, t))
}

fn line_start(src: &str, offset: usize) -> usize {
    src[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

fn indent_of(src: &str, offset: usize) -> &str {
    let start = line_start(src, offset);
    let rest = &src[start..];
    &rest[..rest.len() - rest.trim_start_matches([' ', '\t']).len()]
}

fn var_tag_action(ctx: &Ctx, offset: usize) -> Option<Action> {
    let (stmt, name, t) = assignment_at(ctx, offset)?;
    let at = line_start(ctx.src, stmt.start_byte());
    let indent = indent_of(ctx.src, stmt.start_byte());
    let ty = t.display();
    Some(Action {
        title: format!("Yii2: add @var {ty} ${name}"),
        kind: ActionKind::Refactor,
        changes: vec![Change::Insert {
            path: ctx.path.clone(),
            at: span_at(ctx.src, at, at),
            text: format!("{indent}/** @var {ty} ${name} */\n"),
        }],
        command: None,
        fixes: None,
    })
}

/// Models whose `find()` returns `query_class`.
fn models_of_query(ctx: &Ctx, query_class: &str) -> Vec<String> {
    let mut out: Vec<String> = ctx
        .index
        .user_classes()
        .into_iter()
        .filter(|c| infer::query_class_of(ctx, &c.name).is_some_and(|q| q.eq_ignore_ascii_case(query_class)))
        .map(|c| c.name.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn query_tags_action(ctx: &Ctx, offset: usize) -> Option<Action> {
    let node = ctx.tree.root_node().descendant_for_byte_range(offset, offset)?;
    let class_node =
        crate::syntax::enclosing_class(node).or_else(|| (node.kind() == "class_declaration").then_some(node))?;
    // Only on the class header, not anywhere in its body.
    let body = class_node.child_by_field_name("body")?;
    if offset >= body.start_byte() {
        return None;
    }
    let fqcn = crate::syntax::class_fqcn(class_node, ctx.src, &ctx.scope)?;
    let info = ctx.index.get(&fqcn)?;
    if info.vendor || !ctx.index.is_a(&fqcn, "yii\\db\\ActiveQuery") {
        return None;
    }
    let models = models_of_query(ctx, &fqcn);
    let [model] = models.as_slice() else { return None };
    let has = |m: &str| info.method(m).is_some() || info.doc_methods.iter().any(|d| d.name.eq_ignore_ascii_case(m));
    let mut tags = vec![];
    if !has("one") {
        tags.push(format!("@method \\{model}|null one($db = null)"));
    }
    if !has("all") {
        tags.push(format!("@method \\{model}[] all($db = null)"));
    }
    if tags.is_empty() {
        return None;
    }
    let short = model.rsplit('\\').next().unwrap_or(model);
    let change = match crate::index::doc_comment_before(class_node, ctx.src) {
        Some(doc) => {
            let doc_start = doc.as_ptr() as usize - ctx.src.as_ptr() as usize;
            let close = doc_start + doc.rfind("*/")?;
            let close_line = line_start(ctx.src, close);
            if ctx.src[close_line..close].trim() != "" || close_line <= doc_start {
                return None; // `/** one line */`: leave it alone
            }
            let indent = indent_of(ctx.src, close);
            let text: String = tags.iter().map(|t| format!("{indent}* {t}\n")).collect();
            Change::Insert { path: ctx.path.clone(), at: span_at(ctx.src, close_line, close_line), text }
        }
        None => {
            let at = line_start(ctx.src, class_node.start_byte());
            let indent = indent_of(ctx.src, class_node.start_byte());
            let mut text = format!("{indent}/**\n");
            for t in &tags {
                text.push_str(&format!("{indent} * {t}\n"));
            }
            text.push_str(&format!("{indent} */\n"));
            Change::Insert { path: ctx.path.clone(), at: span_at(ctx.src, at, at), text }
        }
    };
    Some(Action {
        title: format!("Yii2: add one()/all() return types for {short}"),
        kind: ActionKind::Refactor,
        changes: vec![change],
        command: None,
        fixes: None,
    })
}

pub fn actions(ctx: &Ctx, start: usize, _end: usize) -> Vec<Action> {
    var_tag_action(ctx, start).into_iter().chain(query_tags_action(ctx, start)).collect()
}
