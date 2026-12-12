//! Every string an expression may produce, without running it.
//!
//! `$this->render($mobile ? 'index-mobile' : 'index')` or a `getViewPath()`
//! with an `if` that returns one of two folders: we don't decide which branch
//! runs. Both branches are kept, so features can offer every candidate and let
//! the user pick. Supported: string literals, `.` concatenation, `?:`, `??`,
//! `match`, local variables (every assignment in the function, from any
//! branch, `switch` cases included), `.=`, class constants of the same file,
//! `sprintf('%s', ...)`, `__DIR__`, `dirname()`, `DIRECTORY_SEPARATOR` and
//! `Yii::getAlias()`. A part we can't know (a database value, a method call)
//! drops only the candidates that need it and marks the result incomplete.

use crate::php::{self, NameScope};
use crate::project::App;
use std::collections::HashMap;
use std::path::Path;
use tree_sitter::Node;

/// Upper bound on candidates for one expression (combinations of
/// concatenated parts grow fast).
pub const MAX_CANDIDATES: usize = 32;
const MAX_DEPTH: usize = 12;

/// The strings an expression may evaluate to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Strings {
    pub values: Vec<String>,
    /// Some branch could not be evaluated (or the list was cut at
    /// [`MAX_CANDIDATES`]): there may be other values at run time.
    pub incomplete: bool,
}

impl Strings {
    pub fn one(s: impl Into<String>) -> Strings {
        Strings { values: vec![s.into()], incomplete: false }
    }

    pub fn unknown() -> Strings {
        Strings { values: vec![], incomplete: true }
    }

    pub fn push(&mut self, v: String) {
        if self.values.contains(&v) {
            return;
        }
        if self.values.len() >= MAX_CANDIDATES {
            self.incomplete = true;
            return;
        }
        self.values.push(v);
    }

    pub fn union(&mut self, other: Strings) {
        self.incomplete |= other.incomplete;
        for v in other.values {
            self.push(v);
        }
    }

    /// Every `a . b` for `a` in self and `b` in other.
    fn concat(self, other: Strings) -> Strings {
        let mut out = Strings { values: vec![], incomplete: self.incomplete || other.incomplete };
        for a in &self.values {
            for b in &other.values {
                out.push(format!("{a}{b}"));
            }
        }
        out
    }

    fn map(self, f: impl Fn(&str) -> Option<String>) -> Strings {
        let mut out = Strings { values: vec![], incomplete: self.incomplete };
        for v in &self.values {
            match f(v) {
                Some(x) => out.push(x),
                None => out.incomplete = true,
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Answers for expressions that only the caller understands
/// (`parent::getViewPath()`, `$this->id`, ...). `None` = not handled here.
pub type Hook<'h> = &'h dyn Fn(Node) -> Option<Strings>;

pub struct Eval<'a> {
    pub src: &'a str,
    pub file: &'a Path,
    pub scope: &'a NameScope,
    pub apps: &'a [&'a App],
    pub hook: Option<Hook<'a>>,
    depth: usize,
    /// Variables whose values are already known while we evaluate their own
    /// self-referencing assignments (`$v = $v . '/x'`).
    bound: HashMap<String, Strings>,
}

impl<'a> Eval<'a> {
    pub fn new(src: &'a str, file: &'a Path, scope: &'a NameScope, apps: &'a [&'a App]) -> Eval<'a> {
        Eval { src, file, scope, apps, hook: None, depth: 0, bound: HashMap::new() }
    }

    pub fn with_hook(mut self, hook: Hook<'a>) -> Eval<'a> {
        self.hook = Some(hook);
        self
    }

    fn text(&self, n: Node) -> &'a str {
        php::text(n, self.src)
    }

    /// The strings `node` may evaluate to.
    pub fn eval(&mut self, node: Node) -> Strings {
        if self.depth >= MAX_DEPTH {
            return Strings::unknown();
        }
        self.depth += 1;
        let out = self.eval_inner(node);
        self.depth -= 1;
        out
    }

    fn eval_inner(&mut self, node: Node) -> Strings {
        if let Some(h) = self.hook {
            if let Some(s) = h(node) {
                return s;
            }
        }
        match node.kind() {
            "string" | "encapsed_string" => match php::string_value(node, self.src) {
                Some(v) => Strings::one(v),
                None => self.interpolated(node),
            },
            "parenthesized_expression" | "argument" => match php::named_children(node).last() {
                Some(inner) => self.eval(*inner),
                None => Strings::unknown(),
            },
            "conditional_expression" => {
                let mut out = match node.child_by_field_name("body") {
                    Some(body) => self.eval(body),
                    // `a ?: b`: the condition itself is the first value.
                    None => node.child_by_field_name("condition").map(|c| self.eval(c)).unwrap_or_default(),
                };
                match node.child_by_field_name("alternative") {
                    Some(alt) => out.union(self.eval(alt)),
                    None => out.incomplete = true,
                }
                out
            }
            "binary_expression" => {
                let op = node.child_by_field_name("operator").map(|o| self.text(o)).unwrap_or("");
                let (Some(l), Some(r)) = (node.child_by_field_name("left"), node.child_by_field_name("right")) else {
                    return Strings::unknown();
                };
                match op {
                    "." => {
                        let left = self.eval(l);
                        if left.is_empty() {
                            return left;
                        }
                        let right = self.eval(r);
                        left.concat(right)
                    }
                    "??" => {
                        let mut out = self.eval(l);
                        out.union(self.eval(r));
                        out
                    }
                    _ => Strings::unknown(),
                }
            }
            "match_expression" => {
                let mut out = Strings::default();
                let Some(block) = node.child_by_field_name("body") else { return Strings::unknown() };
                // Without `default` an unmatched value throws: no extra value.
                for arm in php::named_children(block) {
                    match arm.child_by_field_name("return_expression") {
                        Some(r) => out.union(self.eval(r)),
                        None => out.incomplete = true,
                    }
                }
                out
            }
            "variable_name" => self.variable(node),
            "name" if self.text(node) == "__DIR__" => self.file_dir(),
            "name" | "qualified_name" if self.text(node).trim_start_matches('\\') == "DIRECTORY_SEPARATOR" => {
                Strings::one("/")
            }
            "class_constant_access_expression" => self.class_constant(node),
            "function_call_expression" => self.function_call(node),
            "scoped_call_expression" => self.static_call(node),
            _ => Strings::unknown(),
        }
    }

    fn file_dir(&self) -> Strings {
        match self.file.parent() {
            Some(d) => Strings::one(d.to_string_lossy().into_owned()),
            None => Strings::unknown(),
        }
    }

    /// `"{$dir}/x"` and `"$name.php"`: concatenation of the parts.
    fn interpolated(&mut self, node: Node) -> Strings {
        if node.kind() != "encapsed_string" {
            return Strings::unknown();
        }
        let mut out = Strings::one("");
        for child in php::named_children(node) {
            let part = match child.kind() {
                "string_content" | "string_value" => Strings::one(self.text(child)),
                "escape_sequence" => Strings::one(unescape(self.text(child))),
                "variable_name" => self.variable(child),
                _ => self.eval(child),
            };
            out = out.concat(part);
            if out.is_empty() {
                return out;
            }
        }
        out
    }

    /// Every value assigned to `$name` in the enclosing function (or file).
    fn variable(&mut self, node: Node) -> Strings {
        let name = self.text(node).to_string();
        if let Some(v) = self.bound.get(&name) {
            return v.clone();
        }
        let Some(scope) = scope_of(node) else { return Strings::unknown() };
        let mut base: Vec<Node> = vec![];
        let mut recursive: Vec<Node> = vec![];
        let mut out = Strings::default();
        for a in assignments_to(scope, &name, self.src) {
            match a.kind() {
                "assignment_expression" => {
                    let Some(right) = a.child_by_field_name("right") else { continue };
                    if mentions(right, &name, self.src) {
                        recursive.push(a);
                    } else {
                        base.push(right);
                    }
                }
                _ => recursive.push(a), // `.=` and other compound assignments
            }
        }
        for right in &base {
            out.union(self.eval(*right));
        }
        if let Some(default) = parameter_default(scope, &name, self.src) {
            // A parameter: the caller may pass anything.
            out.union(self.eval(default));
            out.incomplete = true;
        } else if (base.is_empty() && recursive.is_empty())
            || is_parameter(scope, &name, self.src)
            || is_foreach_or_list_target(scope, &name, self.src)
        {
            // Never assigned here, or set by the caller or a loop.
            out.incomplete = true;
        }
        if recursive.is_empty() {
            return out;
        }
        self.bound.insert(name.clone(), out.clone());
        let mut more = Strings::default();
        for a in recursive {
            let Some(right) = a.child_by_field_name("right") else { continue };
            let op = a.child_by_field_name("operator").map(|o| self.text(o)).unwrap_or("=");
            match (a.kind(), op) {
                ("assignment_expression", _) => more.union(self.eval(right)),
                ("augmented_assignment_expression", ".=") => {
                    let r = self.eval(right);
                    more.union(out.clone().concat(r));
                }
                ("augmented_assignment_expression", "??=") => more.union(self.eval(right)),
                _ => more.incomplete = true,
            }
        }
        self.bound.remove(&name);
        out.union(more);
        out
    }

    /// `self::VIEW` / `static::VIEW` / `ClassName::VIEW` declared in this file.
    fn class_constant(&mut self, node: Node) -> Strings {
        let kids = php::named_children(node);
        let (Some(cls), Some(name)) = (kids.first(), kids.get(1)) else { return Strings::unknown() };
        let cls = self.text(*cls);
        let name = self.text(*name);
        if name == "class" {
            return match cls.to_ascii_lowercase().as_str() {
                "self" | "static" | "parent" => Strings::unknown(),
                _ => Strings::one(self.scope.resolve_class(cls)),
            };
        }
        let root = {
            let mut n = node;
            while let Some(p) = n.parent() {
                n = p;
            }
            n
        };
        let wanted_class = match cls.to_ascii_lowercase().as_str() {
            "self" | "static" => crate::syntax::enclosing_class(node)
                .and_then(|c| c.child_by_field_name("name"))
                .map(|n| self.text(n).to_string()),
            _ => Some(cls.rsplit('\\').next().unwrap_or(cls).to_string()),
        };
        let Some(wanted_class) = wanted_class else { return Strings::unknown() };
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            if matches!(
                n.kind(),
                "class_declaration" | "interface_declaration" | "trait_declaration" | "enum_declaration"
            ) && n.child_by_field_name("name").map(|x| self.text(x) == wanted_class).unwrap_or(false)
            {
                let mut inner = vec![n];
                while let Some(m) = inner.pop() {
                    if m.kind() == "const_element" {
                        let parts = php::named_children(m);
                        if parts.len() >= 2 && self.text(parts[0]) == name {
                            return self.eval(parts[parts.len() - 1]);
                        }
                    }
                    let mut c = m.walk();
                    inner.extend(m.named_children(&mut c));
                }
                return Strings::unknown();
            }
            let mut c = n.walk();
            stack.extend(n.named_children(&mut c));
        }
        Strings::unknown()
    }

    fn call_args<'t>(&self, call: Node<'t>) -> Vec<Node<'t>> {
        call.child_by_field_name("arguments")
            .map(|a| php::named_children(a).into_iter().filter(|x| x.kind() == "argument").collect())
            .unwrap_or_default()
    }

    fn function_call(&mut self, node: Node) -> Strings {
        let Some(f) = node.child_by_field_name("function") else { return Strings::unknown() };
        let fname = self.text(f).trim_start_matches('\\').to_ascii_lowercase();
        let args: Vec<Node> = node
            .child_by_field_name("arguments")
            .map(|a| php::named_children(a).into_iter().filter(|x| x.kind() == "argument").collect())
            .unwrap_or_default();
        match fname.as_str() {
            "dirname" => {
                let Some(a) = args.first() else { return Strings::unknown() };
                let levels = args
                    .get(1)
                    .and_then(|l| php::named_children(*l).last().map(|n| self.text(*n).to_string()))
                    .and_then(|t| t.parse::<usize>().ok())
                    .unwrap_or(1);
                self.eval(*a).map(|v| {
                    let mut p = Path::new(v);
                    for _ in 0..levels {
                        p = p.parent()?;
                    }
                    Some(p.to_string_lossy().into_owned())
                })
            }
            "sprintf" => {
                let Some(fmt) = args.first() else { return Strings::unknown() };
                let formats = self.eval(*fmt);
                let rest: Vec<Strings> = args[1..].iter().map(|a| self.eval(*a)).collect();
                let mut out = Strings { values: vec![], incomplete: formats.incomplete };
                for f in &formats.values {
                    out.union(sprintf(f, &rest));
                }
                out
            }
            "strtolower" | "mb_strtolower" => {
                let Some(a) = args.first() else { return Strings::unknown() };
                self.eval(*a).map(|v| Some(v.to_lowercase()))
            }
            "trim" | "rtrim" | "ltrim" if args.len() == 1 => {
                let a = args[0];
                let f: fn(&str) -> &str = match fname.as_str() {
                    "trim" => str::trim,
                    "rtrim" => str::trim_end,
                    _ => str::trim_start,
                };
                self.eval(a).map(|v| Some(f(v).to_string()))
            }
            _ => Strings::unknown(),
        }
    }

    /// `Yii::getAlias('@app/views')`.
    fn static_call(&mut self, node: Node) -> Strings {
        let scope = node.child_by_field_name("scope").map(|s| self.text(s)).unwrap_or("");
        let name = node.child_by_field_name("name").map(|s| self.text(s)).unwrap_or("");
        if self.scope.resolve_class(scope) == "Yii" && name.eq_ignore_ascii_case("getAlias") {
            let args = self.call_args(node);
            let Some(a) = args.first() else { return Strings::unknown() };
            let apps = self.apps;
            return self.eval(*a).map(|v| {
                if v.starts_with('@') {
                    crate::feat::aliases::resolve(apps, v).map(|p| p.to_string_lossy().into_owned())
                } else {
                    Some(v.to_string())
                }
            });
        }
        Strings::unknown()
    }
}

fn unescape(esc: &str) -> String {
    match esc {
        "\\\\" => "\\".into(),
        "\\$" => "$".into(),
        "\\\"" => "\"".into(),
        "\\n" => "\n".into(),
        "\\t" => "\t".into(),
        other => other.to_string(),
    }
}

/// `sprintf()` with `%s`/`%d` placeholders (and `%%`); anything fancier is unknown.
fn sprintf(fmt: &str, args: &[Strings]) -> Strings {
    let mut out = Strings::one("");
    let mut lit = String::new();
    let mut chars = fmt.chars().peekable();
    let mut next_arg = 0;
    while let Some(c) = chars.next() {
        if c != '%' {
            lit.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => lit.push('%'),
            Some('s') | Some('d') => {
                let Some(a) = args.get(next_arg) else { return Strings::unknown() };
                next_arg += 1;
                out = out.concat(Strings::one(std::mem::take(&mut lit))).concat(a.clone());
            }
            _ => return Strings::unknown(),
        }
    }
    out.concat(Strings::one(lit))
}

fn is_function_like(kind: &str) -> bool {
    matches!(kind, "method_declaration" | "function_definition" | "anonymous_function" | "arrow_function")
}

/// The function (or the whole file) a variable lives in.
pub fn scope_of(node: Node) -> Option<Node> {
    let mut n = node.parent();
    let mut last = node;
    while let Some(x) = n {
        if is_function_like(x.kind()) {
            return Some(x);
        }
        last = x;
        n = x.parent();
    }
    Some(last)
}

/// Nodes below `scope` without entering nested functions.
fn walk_scope<'t>(scope: Node<'t>, mut f: impl FnMut(Node<'t>)) {
    let mut stack = vec![];
    let mut c = scope.walk();
    stack.extend(scope.named_children(&mut c));
    while let Some(n) = stack.pop() {
        if is_function_like(n.kind()) {
            continue;
        }
        f(n);
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
}

/// `$name = ...`, `$name .= ...`, `$name ??= ...` inside `scope`.
pub fn assignments_to<'t>(scope: Node<'t>, name: &str, src: &str) -> Vec<Node<'t>> {
    let mut out = vec![];
    walk_scope(scope, |n| {
        if matches!(n.kind(), "assignment_expression" | "augmented_assignment_expression")
            && n.child_by_field_name("left").map(|l| php::text(l, src) == name).unwrap_or(false)
        {
            out.push(n);
        }
    });
    out.sort_by_key(|n| n.start_byte());
    out
}

fn mentions(node: Node, name: &str, src: &str) -> bool {
    if node.kind() == "variable_name" && php::text(node, src) == name {
        return true;
    }
    let mut c = node.walk();
    let kids: Vec<Node> = node.named_children(&mut c).collect();
    kids.into_iter().any(|k| mentions(k, name, src))
}

fn params_of(scope: Node) -> Vec<Node> {
    scope
        .child_by_field_name("parameters")
        .map(|p| php::named_children(p).into_iter().filter(|x| x.kind().ends_with("parameter")).collect())
        .unwrap_or_default()
}

fn is_parameter(scope: Node, name: &str, src: &str) -> bool {
    params_of(scope)
        .into_iter()
        .any(|p| p.child_by_field_name("name").map(|n| php::text(n, src) == name).unwrap_or(false))
}

fn parameter_default<'t>(scope: Node<'t>, name: &str, src: &str) -> Option<Node<'t>> {
    params_of(scope)
        .into_iter()
        .find(|p| p.child_by_field_name("name").map(|n| php::text(n, src) == name).unwrap_or(false))?
        .child_by_field_name("default_value")
}

/// `foreach (... as $name)` or `[$name] = ...` / `list($name) = ...`.
fn is_foreach_or_list_target(scope: Node, name: &str, src: &str) -> bool {
    let mut found = false;
    walk_scope(scope, |n| {
        if found {
            return;
        }
        if n.kind() == "foreach_statement" {
            let kids = php::named_children(n);
            found = kids.iter().skip(1).any(|k| k.kind() != "compound_statement" && mentions(*k, name, src));
        } else if n.kind() == "assignment_expression" {
            if let Some(l) = n.child_by_field_name("left") {
                if matches!(l.kind(), "list_literal" | "array_creation_expression") && mentions(l, name, src) {
                    found = true;
                }
            }
        }
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_last_return(src: &str) -> Strings {
        let tree = php::parse(src).unwrap();
        let scope = NameScope::from_tree(tree.root_node(), src);
        let mut stack = vec![tree.root_node()];
        let mut last = None;
        while let Some(n) = stack.pop() {
            if n.kind() == "return_statement" && last.map(|l: Node| l.start_byte() < n.start_byte()).unwrap_or(true) {
                last = Some(n);
            }
            let mut c = n.walk();
            stack.extend(n.named_children(&mut c));
        }
        let ret = php::named_children(last.unwrap())[0];
        let apps: Vec<&App> = vec![];
        Eval::new(src, Path::new("/p/controllers/X.php"), &scope, &apps).eval(ret)
    }

    fn vals(s: &Strings) -> Vec<&str> {
        let mut v: Vec<&str> = s.values.iter().map(String::as_str).collect();
        v.sort();
        v
    }

    #[test]
    fn literals_ternaries_and_null_coalescing() {
        let s = eval_last_return("<?php function f($a) { return $a ? 'x' : ($b ?? 'y'); }");
        assert_eq!(vals(&s), ["x", "y"]);
        assert!(s.incomplete, "$b is unknown");
        let s = eval_last_return("<?php function f($a) { return 'a' ?: 'b'; }");
        assert_eq!(vals(&s), ["a", "b"]);
        assert!(!s.incomplete);
    }

    #[test]
    fn variables_from_every_branch() {
        let s = eval_last_return(
            "<?php function f($t) {
                switch ($t) { case 1: $v = 'one'; break; default: $v = \"two\"; }
                if ($t > 5) { $v = 'six'; }
                return $v;
            }",
        );
        assert_eq!(vals(&s), ["one", "six", "two"]);
        assert!(!s.incomplete);
    }

    #[test]
    fn match_and_concatenation() {
        let s = eval_last_return(
            "<?php function f($t) {
                $kind = match ($t) { 1, 2 => 'small', default => 'big' };
                return 'card-' . $kind;
            }",
        );
        assert_eq!(vals(&s), ["card-big", "card-small"]);
    }

    #[test]
    fn self_referencing_assignments() {
        let s = eval_last_return(
            "<?php function f($x) {
                $path = 'base';
                if ($x) { $path = $path . '/redesign'; }
                if ($x > 1) { $path .= '/v2'; }
                return $path;
            }",
        );
        assert_eq!(vals(&s), ["base", "base/redesign", "base/v2"]);
    }

    #[test]
    fn unknown_parts_drop_only_their_candidates() {
        let s = eval_last_return("<?php function f($x) { return $x ? $this->db() : 'ok'; }");
        assert_eq!(vals(&s), ["ok"]);
        assert!(s.incomplete);
        let s = eval_last_return("<?php function f($p = 'def') { return $p; }");
        assert_eq!(vals(&s), ["def"]);
        assert!(s.incomplete);
    }

    #[test]
    fn constants_sprintf_dir_and_interpolation() {
        let s = eval_last_return(
            "<?php class X { const V = 'list'; function f($m) { return sprintf('%s/%s', $m ? 'a' : 'b', self::V); } }",
        );
        assert_eq!(vals(&s), ["a/list", "b/list"]);
        let s = eval_last_return("<?php function f() { return dirname(__DIR__) . '/views'; }");
        assert_eq!(vals(&s), ["/p/views"]);
        let s = eval_last_return("<?php function f($m) { $k = $m ? 'x' : 'y'; return \"item-{$k}\"; }");
        assert_eq!(vals(&s), ["item-x", "item-y"]);
    }

    #[test]
    fn combinations_are_capped() {
        let src = "<?php function f($a) {
            $x = match ($a) { 1 => 'a', 2 => 'b', 3 => 'c', 4 => 'd', 5 => 'e', 6 => 'f', 7 => 'g', default => 'h' };
            return $x . $x . $x;
        }";
        let s = eval_last_return(src);
        assert_eq!(s.values.len(), MAX_CANDIDATES);
        assert!(s.incomplete);
    }
}
