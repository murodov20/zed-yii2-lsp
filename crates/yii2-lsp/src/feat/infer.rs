//! A small, local type inference: enough to know which model class `$model`
//! holds in `$form->field($model, 'title')` or `$model->`. It follows
//! assignments, parameter types, `@var` tags and well-known Yii calls. When
//! it is unsure it returns `None`.

use crate::doc;
use crate::engine::Ctx;
use crate::php;
use crate::syntax;
use tree_sitter::Node;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ty {
    pub class: String,
    /// An array of `class` (e.g. `findAll()`, a has-many relation).
    pub many: bool,
    /// An `ActiveQuery` for `class` (e.g. `Post::find()`).
    pub query: bool,
}

impl Ty {
    pub fn one(class: impl Into<String>) -> Ty {
        Ty { class: class.into().trim_start_matches('\\').to_string(), many: false, query: false }
    }
}

const QUERY_CHAIN: &[&str] = &[
    "where",
    "andwhere",
    "orwhere",
    "filterwhere",
    "andfilterwhere",
    "orfilterwhere",
    "orderby",
    "addorderby",
    "groupby",
    "having",
    "limit",
    "offset",
    "with",
    "joinwith",
    "innerjoinwith",
    "select",
    "addselect",
    "indexby",
    "asarray",
    "distinct",
    "alias",
    "andonCondition",
    "onCondition",
    "via",
    "viatable",
    "inverseof",
    "cache",
    "nocache",
];

/// Picks the first class from a type string like `Post|null` or `Post[]`.
fn ty_from_type(t: &str, self_class: Option<&str>) -> Option<Ty> {
    for part in t.split('|') {
        let p = part.trim().trim_start_matches('?');
        let (base, many) = match p.strip_suffix("[]") {
            Some(b) => (b, true),
            None => (p, false),
        };
        let lower = base.to_ascii_lowercase();
        if matches!(lower.as_str(), "static" | "self" | "$this") {
            if let Some(c) = self_class {
                return Some(Ty { class: c.to_string(), many, query: false });
            }
            continue;
        }
        if doc::is_builtin(base) || base.is_empty() {
            continue;
        }
        return Some(Ty { class: base.trim_start_matches('\\').to_string(), many, query: false });
    }
    None
}

/// The function-like node (method, function, closure) around `node`.
pub fn enclosing_callable(node: Node) -> Option<Node> {
    let mut n = node.parent();
    while let Some(x) = n {
        if matches!(x.kind(), "method_declaration" | "function_definition" | "anonymous_function" | "arrow_function") {
            return Some(x);
        }
        n = x.parent();
    }
    None
}

/// Class of `$this` at `node`: the enclosing class, or `yii\web\View` in a
/// view file (unless a `@var` tag says otherwise).
fn this_class(ctx: &Ctx, node: Node) -> Option<String> {
    if let Some(c) = syntax::enclosing_class(node) {
        return syntax::class_fqcn(c, ctx.src, &ctx.scope);
    }
    if let Some(t) = var_tag(ctx, node, "this") {
        return Some(t.class);
    }
    if crate::feat::views::is_view_file(ctx) {
        return crate::feat::view_context::this_classes(ctx).into_iter().next();
    }
    None
}

/// `/** @var Type $name */` in the enclosing function, or at file level.
fn var_tag(ctx: &Ctx, at: Node, name: &str) -> Option<Ty> {
    let scope_node = enclosing_callable(at).unwrap_or(ctx.tree.root_node());
    let mut stack = vec![scope_node];
    let mut found: Option<(usize, Ty)> = None;
    while let Some(n) = stack.pop() {
        if n.kind() == "comment" && n.start_byte() < at.start_byte() {
            let text = php::text(n, ctx.src);
            for line in text.lines() {
                let Some(i) = line.find("@var") else { continue };
                let tag = line[i..].trim_end().trim_end_matches("*/");
                let d = doc::parse(&format!("/** {tag} */"), &ctx.scope);
                if d.var_name.as_deref() != Some(name) {
                    continue;
                }
                if let Some(t) = d.var.as_deref().and_then(|t| ty_from_type(t, None)) {
                    if found.as_ref().map(|(p, _)| n.start_byte() >= *p).unwrap_or(true) {
                        found = Some((n.start_byte(), t));
                    }
                }
            }
        }
        if n.id() != scope_node.id()
            && matches!(
                n.kind(),
                "anonymous_function"
                    | "arrow_function"
                    | "method_declaration"
                    | "function_definition"
                    | "class_declaration"
            )
        {
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    found.map(|(_, t)| t)
}

/// Infers the type of an expression node.
pub fn type_of(ctx: &Ctx, node: Node) -> Option<Ty> {
    type_of_depth(ctx, node, 0)
}

fn type_of_depth(ctx: &Ctx, node: Node, depth: usize) -> Option<Ty> {
    if depth > 12 {
        return None;
    }
    let src = ctx.src;
    match node.kind() {
        "parenthesized_expression" => type_of_depth(ctx, php::named_children(node).into_iter().next()?, depth + 1),
        "variable_name" => {
            let name = php::text(node, src).trim_start_matches('$');
            if name == "this" {
                return this_class(ctx, node).map(Ty::one);
            }
            variable_type(ctx, node, name, depth)
        }
        "object_creation_expression" => {
            let cls = php::named_children(node).into_iter().find(|n| matches!(n.kind(), "name" | "qualified_name"))?;
            Some(Ty::one(ctx.scope.resolve_class(php::text(cls, src))))
        }
        "scoped_call_expression" => {
            let scope_text = php::text(node.child_by_field_name("scope")?, src);
            let class = match scope_text.to_ascii_lowercase().as_str() {
                "self" | "static" => this_class(ctx, node)?,
                "parent" => {
                    let c = this_class(ctx, node)?;
                    ctx.index.get(&c)?.parent.clone()?
                }
                _ => ctx.scope.resolve_class(scope_text),
            };
            let name = php::text(node.child_by_field_name("name")?, src).to_ascii_lowercase();
            match name.as_str() {
                "findone" | "instance" => Some(Ty::one(class)),
                "findall" => Some(Ty { class, many: true, query: false }),
                "find" | "findbysql" => Some(Ty { class, many: false, query: true }),
                _ => {
                    let (_, m) = ctx.index.find_method(&class, &name)?;
                    ty_from_type(m.ret.as_deref()?, Some(&class))
                }
            }
        }
        "member_call_expression" | "nullsafe_member_call_expression" => {
            let recv = type_of_depth(ctx, node.child_by_field_name("object")?, depth + 1)?;
            let name = php::text(node.child_by_field_name("name")?, src);
            let lower = name.to_ascii_lowercase();
            if recv.query {
                return match lower.as_str() {
                    "one" => Some(Ty::one(recv.class)),
                    "all" => Some(Ty { class: recv.class, many: true, query: false }),
                    l if QUERY_CHAIN.iter().any(|q| q.eq_ignore_ascii_case(l)) => Some(recv),
                    _ => None,
                };
            }
            if recv.many {
                return None;
            }
            let (_, m) = ctx.index.find_method(&recv.class, name)?;
            if let Some(rel) = &m.relation {
                return Some(Ty { class: rel.class.clone()?, many: false, query: true });
            }
            let ret = m.ret.as_deref()?;
            let t = ty_from_type(ret, Some(&recv.class))?;
            if t.class.eq_ignore_ascii_case("yii\\db\\ActiveQuery")
                || t.class.eq_ignore_ascii_case("yii\\db\\ActiveQueryInterface")
            {
                return None;
            }
            Some(t)
        }
        "member_access_expression" | "nullsafe_member_access_expression" => {
            let obj = node.child_by_field_name("object")?;
            let name = php::text(node.child_by_field_name("name")?, src);
            if syntax::is_yii_app(obj, src, &ctx.scope) {
                return ctx.apps.iter().find_map(|a| a.components.get(name)?.class.clone()).map(Ty::one);
            }
            if name == "context"
                && php::text(obj, src) == "$this"
                && syntax::enclosing_class(node).is_none()
                && enclosing_callable(node)
                    .map(|c| !matches!(c.kind(), "method_declaration" | "function_definition"))
                    .unwrap_or(true)
                && crate::feat::views::is_view_file(ctx)
            {
                return crate::feat::view_context::context_type(ctx);
            }
            let recv = type_of_depth(ctx, obj, depth + 1)?;
            if recv.many || recv.query {
                return None;
            }
            if name == "identity" && ctx.index.is_a(&recv.class, "yii\\web\\User") {
                if let Some(id) =
                    ctx.apps.iter().find_map(|a| a.components.get("user").and_then(|c| c.identity_class.clone()))
                {
                    return Some(Ty::one(id));
                }
            }
            member_type(ctx, &recv.class, name)
        }
        "scoped_property_access_expression" => {
            if syntax::is_yii_app(node, src, &ctx.scope) {
                return ctx.apps.first().map(|a| Ty::one(a.class.clone()));
            }
            None
        }
        _ => None,
    }
}

/// Type of `$obj->name` for an object of `class`.
pub fn member_type(ctx: &Ctx, class: &str, name: &str) -> Option<Ty> {
    if let Some((_, p)) = ctx.index.find_prop(class, name) {
        if let Some(t) = p.ty.as_deref().and_then(|t| ty_from_type(t, Some(class))) {
            return Some(t);
        }
    }
    if let Some((_, p)) = ctx.index.find_doc_prop(class, name) {
        if let Some(t) = p.ty.as_deref().and_then(|t| ty_from_type(t, Some(class))) {
            return Some(t);
        }
    }
    let getter = format!("get{name}");
    let (_, m) = ctx.index.find_method(class, &getter)?;
    if let Some(rel) = &m.relation {
        return Some(Ty { class: rel.class.clone()?, many: rel.many, query: false });
    }
    ty_from_type(m.ret.as_deref()?, Some(class))
}

/// Type of the variable `$name` where it is used at `at`.
pub fn variable_type_at(ctx: &Ctx, at: Node, name: &str) -> Option<Ty> {
    variable_type(ctx, at, name, 0)
}

/// Type of `$name` where it is used at `at`.
fn variable_type(ctx: &Ctx, at: Node, name: &str, depth: usize) -> Option<Ty> {
    if let Some(t) = var_tag(ctx, at, name) {
        return Some(t);
    }
    let callable = enclosing_callable(at);
    // Parameter with a declared type.
    if let Some(f) = callable {
        if let Some(params) = f.child_by_field_name("parameters") {
            for p in php::named_children(params) {
                let pn = p.child_by_field_name("name").map(|n| php::text(n, ctx.src).trim_start_matches('$'));
                if pn == Some(name) {
                    let t = p.child_by_field_name("type")?;
                    let resolved = doc::resolve_type(php::text(t, ctx.src), &ctx.scope);
                    return ty_from_type(&resolved, None);
                }
            }
        }
    }
    // Last assignment (or foreach) before the use.
    let body = callable.and_then(|f| f.child_by_field_name("body")).unwrap_or(ctx.tree.root_node());
    let mut best: Option<(usize, Node, bool)> = None;
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        if n.start_byte() >= at.start_byte() {
            continue;
        }
        match n.kind() {
            "assignment_expression" => {
                if let (Some(l), Some(r)) = (n.child_by_field_name("left"), n.child_by_field_name("right")) {
                    if l.kind() == "variable_name"
                        && php::text(l, ctx.src).trim_start_matches('$') == name
                        && r.end_byte() <= at.start_byte()
                        && best.map(|(p, _, _)| n.start_byte() > p).unwrap_or(true)
                    {
                        best = Some((n.start_byte(), r, false));
                    }
                }
            }
            "foreach_statement" => {
                let kids = php::named_children(n);
                // foreach (expr as $v) / (expr as $k => $v)
                if kids.len() >= 2 {
                    let value_var = match kids[1].kind() {
                        "pair" => php::named_children(kids[1]).last().copied(),
                        _ => Some(kids[1]),
                    };
                    if let Some(v) = value_var {
                        if php::text(v, ctx.src).trim_start_matches('&').trim_start_matches('$') == name
                            && best.map(|(p, _, _)| n.start_byte() > p).unwrap_or(true)
                        {
                            best = Some((n.start_byte(), kids[0], true));
                        }
                    }
                }
            }
            "anonymous_function" | "arrow_function" | "function_definition" | "method_declaration"
                if n.id() != body.id() =>
            {
                continue;
            }
            _ => {}
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    if let Some((_, expr, is_foreach)) = best {
        let t = type_of_depth(ctx, expr, depth + 1)?;
        return if is_foreach {
            if t.many {
                Some(Ty::one(t.class))
            } else {
                None
            }
        } else {
            Some(t)
        };
    }
    // A view file: variables passed by the controller.
    if callable.is_none() && crate::feat::views::is_view_file(ctx) {
        return crate::feat::view_context::var_type(ctx, name);
    }
    None
}

/// The class a model argument (like `$model` in `field($model, 'x')`) holds.
pub fn model_class(ctx: &Ctx, node: Node) -> Option<String> {
    let t = type_of(ctx, node)?;
    if t.many || t.query {
        return None;
    }
    Some(t.class)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_strings() {
        assert_eq!(ty_from_type("null|\\app\\models\\Post", None), Some(Ty::one("app\\models\\Post")));
        assert!(ty_from_type("Post[]", None).unwrap().many);
        assert_eq!(ty_from_type("static", Some("A")), Some(Ty::one("A")));
        assert_eq!(ty_from_type("string|int", None), None);
    }
}
