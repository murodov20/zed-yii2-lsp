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
    /// The query class when it is not `yii\db\ActiveQuery` itself (a model
    /// whose `find()` returns its own `PostQuery`).
    pub query_class: Option<String>,
    /// May be `null` (`one()`, `findOne()`).
    pub nullable: bool,
}

impl Ty {
    pub fn one(class: impl Into<String>) -> Ty {
        Ty {
            class: class.into().trim_start_matches('\\').to_string(),
            many: false,
            query: false,
            query_class: None,
            nullable: false,
        }
    }

    pub fn many(class: impl Into<String>) -> Ty {
        Ty { many: true, ..Ty::one(class) }
    }

    pub fn or_null(self) -> Ty {
        Ty { nullable: true, ..self }
    }

    /// An active query for records of `class`.
    pub fn query(class: impl Into<String>, query_class: Option<String>) -> Ty {
        Ty { query: true, query_class, ..Ty::one(class) }
    }

    /// The type written the PHPDoc way: `\app\models\Post|null`,
    /// `\app\models\Post[]`, `\yii\db\ActiveQuery<\app\models\Post>`.
    pub fn display(&self) -> String {
        if self.query {
            let q = self.query_class.as_deref().unwrap_or("yii\\db\\ActiveQuery");
            return format!("\\{q}<\\{}>", self.class);
        }
        let mut s = format!("\\{}", self.class);
        if self.many {
            s.push_str("[]");
        }
        if self.nullable {
            s.push_str("|null");
        }
        s
    }
}

/// `ActiveQuery` classes whose methods keep the query type.
const BASE_QUERIES: &[&str] = &["yii\\db\\ActiveQuery", "yii\\db\\Query", "yii\\db\\ActiveQueryInterface"];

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
    let nullable = t.split('|').any(|p| p.trim().eq_ignore_ascii_case("null")) || t.trim_start().starts_with('?');
    for part in split_top(t) {
        let p = part.trim().trim_start_matches('?');
        let (base, many) = match p.strip_suffix("[]") {
            Some(b) => (b, true),
            None => (p, false),
        };
        // `ActiveQuery<static>`: the class without its type arguments.
        let base = base.split('<').next().unwrap_or(base).trim();
        let lower = base.to_ascii_lowercase();
        if matches!(lower.as_str(), "static" | "self" | "$this") {
            if let Some(c) = self_class {
                return Some(Ty { many, nullable, ..Ty::one(c) });
            }
            continue;
        }
        if doc::is_builtin(base)
            || base.is_empty()
            || !base.chars().all(|c| c.is_alphanumeric() || c == '\\' || c == '_')
        {
            continue;
        }
        return Some(Ty { many, nullable, ..Ty::one(base) });
    }
    None
}

/// Splits a union type at the top level (not inside `<...>`).
fn split_top(t: &str) -> Vec<&str> {
    let mut out = vec![];
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in t.char_indices() {
        match c {
            '<' | '(' | '{' => depth += 1,
            '>' | ')' | '}' => depth -= 1,
            '|' if depth == 0 => {
                out.push(&t[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&t[start..]);
    out
}

/// The query class a model's `find()` returns, when the model (or one of its
/// project parents) overrides `find()` with its own `ActiveQuery` subclass.
pub fn query_class_of(ctx: &Ctx, model: &str) -> Option<String> {
    let (owner, m) = ctx.index.find_method(model, "find")?;
    if owner.vendor && owner.name.starts_with("yii\\") {
        return None;
    }
    let t = ty_from_type(m.ret.as_deref()?, Some(model))?;
    if t.many || BASE_QUERIES.iter().any(|b| t.class.eq_ignore_ascii_case(b)) {
        return None;
    }
    if ctx.index.is_a(&t.class, "yii\\db\\ActiveQuery") || ctx.index.is_a(&t.class, "yii\\db\\ActiveQueryInterface") {
        return Some(t.class);
    }
    None
}

/// The class named by the first argument of `Yii::createObject()` or
/// `Yii::$container->get()`: `'app\Foo'`, `Foo::class` or
/// `['class' => Foo::class, ...]`.
fn created_class(ctx: &Ctx, call: Node) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let first = php::named_children(args).into_iter().find(|a| a.kind() == "argument")?;
    let value = syntax::arg_value(first)?;
    class_expr(ctx, value)
}

fn class_expr(ctx: &Ctx, value: Node) -> Option<String> {
    let src = ctx.src;
    match value.kind() {
        "string" | "encapsed_string" => {
            let lit = syntax::lit_of(value, src)?;
            let v = lit.value.as_deref()?.replace("\\\\", "\\");
            let v = v.trim_start_matches('\\');
            if v.is_empty() || !v.chars().all(|c| c.is_alphanumeric() || c == '\\' || c == '_') {
                return None;
            }
            Some(v.to_string())
        }
        "class_constant_access_expression" => {
            let parts = php::named_children(value);
            if parts.len() != 2 || !php::text(parts[1], src).eq_ignore_ascii_case("class") {
                return None;
            }
            let w = php::text(parts[0], src);
            match w.to_ascii_lowercase().as_str() {
                "self" | "static" => this_class(ctx, value),
                "parent" => None,
                _ if w.starts_with('$') => None,
                _ => Some(ctx.scope.resolve_class(w)),
            }
        }
        "array_creation_expression" => {
            for el in php::named_children(value) {
                if el.kind() != "array_element_initializer" {
                    continue;
                }
                let kids = php::named_children(el);
                if kids.len() != 2 {
                    continue;
                }
                let key = syntax::lit_of(kids[0], src).and_then(|l| l.value.clone());
                if matches!(key.as_deref(), Some("class") | Some("__class")) {
                    return class_expr(ctx, kids[1]);
                }
            }
            None
        }
        _ => None,
    }
}

/// True for `Yii::$container` (or `\Yii::$container`).
fn is_yii_container(node: Node, ctx: &Ctx) -> bool {
    if node.kind() != "scoped_property_access_expression" {
        return false;
    }
    let (Some(sc), Some(name)) = (node.child_by_field_name("scope"), node.child_by_field_name("name")) else {
        return false;
    };
    php::text(name, ctx.src) == "$container" && ctx.scope.resolve_class(php::text(sc, ctx.src)) == "Yii"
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
            if class == "Yii" && name == "createobject" {
                return created_class(ctx, node).map(Ty::one);
            }
            match name.as_str() {
                "findone" => Some(Ty::one(class).or_null()),
                "instance" => Some(Ty::one(class)),
                "findall" => Some(Ty::many(class)),
                "find" | "findbysql" => {
                    let q = query_class_of(ctx, &class);
                    Some(Ty::query(class, q))
                }
                _ => {
                    let (_, m) = ctx.index.find_method(&class, &name)?;
                    ty_from_type(m.ret.as_deref()?, Some(&class))
                }
            }
        }
        "member_call_expression" | "nullsafe_member_call_expression" => {
            let obj = node.child_by_field_name("object")?;
            let name = php::text(node.child_by_field_name("name")?, src);
            let lower = name.to_ascii_lowercase();
            if lower == "get" && is_yii_container(obj, ctx) {
                return created_class(ctx, node).map(Ty::one);
            }
            let recv = type_of_depth(ctx, obj, depth + 1)?;
            if recv.query {
                return query_method(ctx, recv, &lower);
            }
            if recv.many {
                return None;
            }
            let (_, m) = ctx.index.find_method(&recv.class, name)?;
            if let Some(rel) = &m.relation {
                let related = rel.class.clone()?;
                let q = query_class_of(ctx, &related);
                return Some(Ty::query(related, q));
            }
            let ret = m.ret.as_deref()?;
            let t = ty_from_type(ret, Some(&recv.class))?;
            if BASE_QUERIES.iter().any(|b| t.class.eq_ignore_ascii_case(b)) {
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

/// What `$query->name()` gives for an active query of `recv.class`.
fn query_method(ctx: &Ctx, recv: Ty, lower: &str) -> Option<Ty> {
    let qc = recv.query_class.clone().unwrap_or_else(|| "yii\\db\\ActiveQuery".into());
    // A method the custom query class declares itself wins (a scope like
    // `active()`, or an `one()` override with its own return type).
    if let Some((owner, m)) = ctx.index.find_method(&qc, lower) {
        if !(owner.vendor && owner.name.starts_with("yii\\")) {
            let t = m.ret.as_deref().and_then(|r| ty_from_type(r, Some(&qc)));
            return match t {
                Some(t) if t.class.eq_ignore_ascii_case(&qc) && !t.many => Some(recv),
                Some(t) if (lower == "one" || lower == "all") && ctx.index.is_a(&t.class, &recv.class) => Some(t),
                _ if lower == "one" => Some(Ty::one(recv.class).or_null()),
                _ if lower == "all" => Some(Ty::many(recv.class)),
                _ => None,
            };
        }
    }
    match lower {
        "one" => Some(Ty::one(recv.class).or_null()),
        "all" => Some(Ty::many(recv.class)),
        // `asArray()` makes `one()`/`all()` return arrays.
        "asarray" => None,
        l if QUERY_CHAIN.iter().any(|q| q.eq_ignore_ascii_case(l)) => Some(recv),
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
        let related = rel.class.clone()?;
        return Some(if rel.many { Ty::many(related) } else { Ty::one(related).or_null() });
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
        assert_eq!(ty_from_type("null|\\app\\models\\Post", None), Some(Ty::one("app\\models\\Post").or_null()));
        assert_eq!(ty_from_type("ActiveQuery<static>", None), Some(Ty::one("ActiveQuery")));
        assert_eq!(ty_from_type("array<int, Foo>|Bar", None), Some(Ty::one("Bar")));
        assert_eq!(ty_from_type("T|null", None), Some(Ty::one("T").or_null()));
        assert!(ty_from_type("Post[]", None).unwrap().many);
        assert_eq!(ty_from_type("static", Some("A")), Some(Ty::one("A")));
        assert_eq!(ty_from_type("string|int", None), None);
    }
}
