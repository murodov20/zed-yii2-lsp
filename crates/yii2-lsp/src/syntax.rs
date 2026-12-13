//! Where is the cursor? Helpers that describe the syntax around an offset:
//! the string literal it is in, the call that string is an argument of, and
//! the array keys on the way. Most Yii features are "a string in a known
//! place" (a view name in `render()`, a route in `Url::to([...])`, ...).

use crate::php::{self, NameScope};
use tree_sitter::{Node, Tree};

/// A string literal around the cursor.
#[derive(Clone, Debug)]
pub struct StringLit<'t> {
    pub node: Node<'t>,
    /// Decoded value (`None` when it has interpolation).
    pub value: Option<String>,
    /// Raw text between the opening quote and the cursor.
    pub prefix: String,
    /// Byte range of the text between the quotes.
    pub content_start: usize,
    pub content_end: usize,
}

/// One step from a string up through array literals.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    /// String key of the element, if it has one.
    pub key: Option<String>,
    /// Position of the element in its array (counting all elements).
    pub index: usize,
    /// The string is the key itself (`'here' => ...`).
    pub is_key: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CallKind {
    Function,
    /// `$obj->name(...)`
    Method,
    /// `Class::name(...)`
    Static,
    /// `new Class(...)`
    New,
}

/// A call that (directly or through arrays) contains the string.
#[derive(Clone, Debug)]
pub struct Call<'t> {
    pub node: Node<'t>,
    pub kind: CallKind,
    /// Function or method name (as written), empty for `new`.
    pub name: String,
    /// Resolved class for static calls and `new` (`self`/`static` stay as is).
    pub class: Option<String>,
    /// Source text of the object for method calls (`$this`, `Yii::$app->user`).
    pub receiver: Option<String>,
    pub receiver_node: Option<Node<'t>>,
    pub arg_index: usize,
    pub arg_name: Option<String>,
    pub args: Vec<Node<'t>>,
}

/// What surrounds a string literal.
#[derive(Clone, Debug)]
pub enum Place<'t> {
    Arg(Call<'t>),
    /// Index of a subscript: `$base['here']`.
    Subscript {
        base: Node<'t>,
    },
    /// `return ...;` inside a method or function.
    Return {
        function: Option<Node<'t>>,
    },
    /// Default value of a class property: `public $css = [...]`.
    PropertyDefault {
        property: String,
        class: Option<Node<'t>>,
    },
    /// `$var = ...`
    Assign {
        left: Node<'t>,
    },
    Other,
}

#[derive(Clone, Debug)]
pub struct StringContext<'t> {
    pub lit: StringLit<'t>,
    /// Array steps from the string outwards (innermost first).
    pub slots: Vec<Slot>,
    pub place: Place<'t>,
    /// The outermost array literal on the way (if any).
    pub outer_array: Option<Node<'t>>,
}

impl<'t> StringContext<'t> {
    pub fn call(&self) -> Option<&Call<'t>> {
        match &self.place {
            Place::Arg(c) => Some(c),
            _ => None,
        }
    }

    /// The string is directly an argument (not inside an array).
    pub fn is_direct_arg(&self, index: usize) -> bool {
        self.slots.is_empty() && self.call().map(|c| c.arg_index == index).unwrap_or(false)
    }

    /// Key path from the outermost array to the string's element (string
    /// keys only; positional elements give `None`).
    pub fn key_path(&self) -> Vec<Option<String>> {
        self.slots.iter().rev().map(|s| s.key.clone()).collect()
    }
}

/// Finds the string literal that contains `offset` (strictly between the
/// quotes, or at the closing quote).
pub fn string_at<'t>(tree: &'t Tree, src: &str, offset: usize) -> Option<StringLit<'t>> {
    let mut node = tree.root_node().descendant_for_byte_range(offset, offset)?;
    loop {
        if matches!(node.kind(), "string" | "encapsed_string") {
            break;
        }
        node = node.parent()?;
    }
    let (start, end) = (node.start_byte(), node.end_byte());
    let raw = &src[start..end];
    let quote = raw.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let content_start = start + 1;
    let closed = raw.len() >= 2 && raw.ends_with(quote) && !raw[..raw.len() - 1].ends_with('\\');
    let content_end = if closed { end - 1 } else { end };
    if offset < content_start || offset > content_end {
        return None;
    }
    Some(StringLit {
        node,
        value: php::string_value(node, src),
        prefix: src[content_start..offset].to_string(),
        content_start,
        content_end,
    })
}

/// The string at `offset` and where it sits.
pub fn string_context<'t>(tree: &'t Tree, src: &str, offset: usize, scope: &NameScope) -> Option<StringContext<'t>> {
    let lit = string_at(tree, src, offset)?;
    Some(context_of(lit, src, scope))
}

/// Describes where an arbitrary string literal node sits.
pub fn context_of<'t>(lit: StringLit<'t>, src: &str, scope: &NameScope) -> StringContext<'t> {
    let mut slots = vec![];
    let mut outer_array = None;
    let mut node = lit.node;
    let place = loop {
        let Some(parent) = node.parent() else { break Place::Other };
        match parent.kind() {
            "array_element_initializer" => {
                let kids = php::named_children(parent);
                let is_pair = kids.len() >= 2 && has_arrow(parent);
                let is_key = is_pair && kids.first().map(|k| k.id() == node.id()).unwrap_or(false);
                let key = if is_pair { kids.first().and_then(|k| php::string_value(*k, src)) } else { None };
                let array = parent.parent();
                let index = array
                    .map(|a| {
                        php::named_children(a)
                            .iter()
                            .filter(|c| c.kind() == "array_element_initializer")
                            .position(|c| c.id() == parent.id())
                            .unwrap_or(0)
                    })
                    .unwrap_or(0);
                slots.push(Slot { key, index, is_key });
                match array {
                    Some(a) if a.kind() == "array_creation_expression" => {
                        outer_array = Some(a);
                        node = a;
                    }
                    _ => break Place::Other,
                }
            }
            "argument" => {
                let Some(args) = parent.parent() else { break Place::Other };
                let Some(call) = args.parent() else { break Place::Other };
                let arg_nodes: Vec<Node> =
                    php::named_children(args).into_iter().filter(|a| a.kind() == "argument").collect();
                let arg_index = arg_nodes.iter().position(|a| a.id() == parent.id()).unwrap_or(0);
                let arg_name = parent.child_by_field_name("name").map(|n| php::text(n, src).to_string());
                match describe_call(call, src, scope, arg_index, arg_name, arg_nodes) {
                    Some(c) => break Place::Arg(c),
                    None => break Place::Other,
                }
            }
            "subscript_expression" => {
                let kids = php::named_children(parent);
                if kids.len() == 2 && kids[1].id() == node.id() {
                    break Place::Subscript { base: kids[0] };
                }
                break Place::Other;
            }
            "return_statement" => {
                let mut f = parent.parent();
                while let Some(n) = f {
                    if matches!(n.kind(), "method_declaration" | "function_definition") {
                        break;
                    }
                    f = n.parent();
                }
                break Place::Return { function: f };
            }
            "property_element" => {
                let property = parent
                    .child_by_field_name("name")
                    .map(|n| php::text(n, src).trim_start_matches('$').to_string())
                    .unwrap_or_default();
                let mut c = parent.parent();
                while let Some(n) = c {
                    if n.kind() == "class_declaration" {
                        break;
                    }
                    c = n.parent();
                }
                break Place::PropertyDefault { property, class: c };
            }
            "assignment_expression" => match parent.child_by_field_name("left") {
                Some(left) if left.id() != node.id() => break Place::Assign { left },
                _ => break Place::Other,
            },
            "parenthesized_expression" => node = parent,
            _ => break Place::Other,
        }
    };
    StringContext { lit, slots, place, outer_array }
}

fn has_arrow(element: Node) -> bool {
    let mut c = element.walk();
    let found = element.children(&mut c).any(|ch| ch.kind() == "=>");
    found
}

/// Builds a [`Call`] for a call node.
pub fn describe_call<'t>(
    call: Node<'t>,
    src: &str,
    scope: &NameScope,
    arg_index: usize,
    arg_name: Option<String>,
    args: Vec<Node<'t>>,
) -> Option<Call<'t>> {
    let text = |n: Node| php::text(n, src).to_string();
    let (kind, name, class, receiver_node) = match call.kind() {
        "function_call_expression" => (CallKind::Function, call.child_by_field_name("function").map(text)?, None, None),
        "member_call_expression" | "nullsafe_member_call_expression" => {
            let obj = call.child_by_field_name("object")?;
            (CallKind::Method, call.child_by_field_name("name").map(text)?, None, Some(obj))
        }
        "scoped_call_expression" => {
            let sc = call.child_by_field_name("scope").map(text)?;
            let class = if matches!(sc.to_ascii_lowercase().as_str(), "self" | "static" | "parent") {
                sc
            } else {
                scope.resolve_class(&sc)
            };
            (CallKind::Static, call.child_by_field_name("name").map(text)?, Some(class), None)
        }
        "object_creation_expression" => {
            let cls = php::named_children(call).into_iter().find(|n| matches!(n.kind(), "name" | "qualified_name"))?;
            (CallKind::New, String::new(), Some(scope.resolve_class(php::text(cls, src))), None)
        }
        _ => return None,
    };
    Some(Call {
        node: call,
        kind,
        name,
        class,
        receiver: receiver_node.map(text),
        receiver_node,
        arg_index,
        arg_name,
        args,
    })
}

/// The value node of an argument (skipping a named-argument label).
pub fn arg_value(arg: Node) -> Option<Node> {
    php::named_children(arg).into_iter().rfind(|n| n.kind() != "name" || arg.child_by_field_name("name") != Some(*n))
}

/// Innermost class declaration around a node.
pub fn enclosing_class(node: Node) -> Option<Node> {
    let mut n = node.parent();
    while let Some(x) = n {
        if matches!(x.kind(), "class_declaration" | "trait_declaration") {
            return Some(x);
        }
        n = x.parent();
    }
    None
}

/// Innermost method or function around a node.
pub fn enclosing_function(node: Node) -> Option<Node> {
    let mut n = node.parent();
    while let Some(x) = n {
        if matches!(x.kind(), "method_declaration" | "function_definition") {
            return Some(x);
        }
        n = x.parent();
    }
    None
}

/// Fully qualified name of a class declaration node.
pub fn class_fqcn(class: Node, src: &str, scope: &NameScope) -> Option<String> {
    let name = php::text(class.child_by_field_name("name")?, src);
    Some(if scope.namespace.is_empty() { name.to_string() } else { format!("{}\\{name}", scope.namespace) })
}

/// Name of a method or function declaration node.
pub fn function_name<'s>(f: Node, src: &'s str) -> Option<&'s str> {
    Some(php::text(f.child_by_field_name("name")?, src))
}

/// True when `node` is `Yii::$app` (or `\Yii::$app`) and `Yii` is the global class.
pub fn is_yii_app(node: Node, src: &str, scope: &NameScope) -> bool {
    if node.kind() != "scoped_property_access_expression" {
        return false;
    }
    let (Some(sc), Some(name)) = (node.child_by_field_name("scope"), node.child_by_field_name("name")) else {
        return false;
    };
    php::text(name, src) == "$app" && scope.resolve_class(php::text(sc, src)) == "Yii"
}

/// `Yii::$app->id` (property access) for some component id.
pub fn yii_app_member<'s>(node: Node, src: &'s str, scope: &NameScope) -> Option<&'s str> {
    if node.kind() != "member_access_expression" {
        return None;
    }
    let obj = node.child_by_field_name("object")?;
    if !is_yii_app(obj, src, scope) {
        return None;
    }
    Some(php::text(node.child_by_field_name("name")?, src))
}

/// True when the receiver means "the component `id`": `Yii::$app->id`,
/// `Yii::$app->getId()` or (for `user`) `Yii::$app->getUser()`.
pub fn is_component_receiver(node: Node, src: &str, scope: &NameScope, id: &str) -> bool {
    if yii_app_member(node, src, scope) == Some(id) {
        return true;
    }
    if node.kind() == "member_call_expression" {
        if let (Some(obj), Some(name)) = (node.child_by_field_name("object"), node.child_by_field_name("name")) {
            let mut chars = id.chars();
            let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
            let getter = format!("get{first}{}", chars.as_str());
            return is_yii_app(obj, src, scope) && php::text(name, src).eq_ignore_ascii_case(&getter);
        }
    }
    false
}

/// All string literal nodes in a subtree.
pub fn strings_in<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut out = vec![];
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "string" | "encapsed_string") {
            out.push(n);
            continue;
        }
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            stack.push(ch);
        }
    }
    out.sort_by_key(|n| n.start_byte());
    out
}

/// A [`StringLit`] for a whole string node (prefix = full content).
pub fn lit_of<'t>(node: Node<'t>, src: &str) -> Option<StringLit<'t>> {
    let (start, end) = (node.start_byte(), node.end_byte());
    if end < start + 2 {
        return None;
    }
    let raw = &src[start..end];
    let q = raw.chars().next()?;
    if q != '\'' && q != '"' {
        return None;
    }
    Some(StringLit {
        node,
        value: php::string_value(node, src),
        prefix: src[start + 1..end - 1].to_string(),
        content_start: start + 1,
        content_end: end - 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_of(src_with_cursor: &str, f: impl FnOnce(&StringContext, &str)) {
        let offset = src_with_cursor.find('|').unwrap();
        let src = src_with_cursor.replace('|', "");
        let tree = php::parse(&src).unwrap();
        let scope = NameScope::from_tree(tree.root_node(), &src);
        let c = string_context(&tree, &src, offset, &scope).expect("no string at cursor");
        f(&c, &src);
    }

    #[test]
    fn direct_argument() {
        ctx_of("<?php $this->render('vi|ew', []);", |c, _| {
            assert_eq!(c.lit.prefix, "vi");
            assert_eq!(c.lit.value.as_deref(), Some("view"));
            let call = c.call().unwrap();
            assert_eq!(call.kind, CallKind::Method);
            assert_eq!(call.name, "render");
            assert_eq!(call.receiver.as_deref(), Some("$this"));
            assert!(c.is_direct_arg(0));
        });
    }

    #[test]
    fn inside_arrays() {
        ctx_of("<?php use yii\\helpers\\Url; Url::to(['site/|index', 'id' => 1]);", |c, _| {
            let call = c.call().unwrap();
            assert_eq!(call.class.as_deref(), Some("yii\\helpers\\Url"));
            assert_eq!(c.slots, vec![Slot { key: None, index: 0, is_key: false }]);
        });
        ctx_of("<?php X::widget(['options' => ['cl|' => 1]]);", |c, _| {
            assert_eq!(c.slots.len(), 2);
            assert!(c.slots[0].is_key);
            assert_eq!(c.key_path(), vec![Some("options".to_string()), Some("cl".to_string())]);
        });
    }

    #[test]
    fn subscripts_returns_and_properties() {
        ctx_of("<?php $x = Yii::$app->params['ad|'];", |c, src| {
            let Place::Subscript { base } = c.place else { panic!() };
            assert_eq!(php::text(base, src), "Yii::$app->params");
        });
        ctx_of("<?php class A { function tableName() { return '{{%p|}}'; } }", |c, src| {
            let Place::Return { function: Some(f) } = c.place else { panic!() };
            assert_eq!(function_name(f, src), Some("tableName"));
        });
        ctx_of("<?php class A { public $css = ['a|.css']; }", |c, _| {
            let Place::PropertyDefault { property, .. } = &c.place else { panic!() };
            assert_eq!(property, "css");
        });
    }

    #[test]
    fn empty_and_double_quoted() {
        ctx_of("<?php f(\"|\");", |c, _| assert_eq!(c.lit.prefix, ""));
        ctx_of("<?php f('|');", |c, _| assert_eq!(c.lit.value.as_deref(), Some("")));
    }
}
