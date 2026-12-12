//! Static, partial evaluation of Yii 2 configuration and entry scripts.
//!
//! This never executes PHP. It walks the syntax tree and understands the small
//! subset of PHP that configuration files are written in: literals, arrays,
//! `::class`, `__DIR__`, `dirname()`, string concatenation, `require`/`include`,
//! `ArrayHelper::merge()`, `array_merge()`, `UnsetArrayValue`, `ReplaceArrayValue`,
//! variables, array element assignment, `if` (both branches are taken and
//! marked conditional unless the condition is known), `define()` and
//! `Yii::setAlias()`. Anything else becomes [`Value::Unknown`], and the rest of
//! the file is still used.

use crate::php::{self, NameScope};
use crate::text::{span_at, Span};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use tree_sitter::Node;

const MAX_INCLUDE_DEPTH: usize = 24;
const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(untagged)]
pub enum Key {
    Int(i64),
    Str(String),
}

impl Key {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Key::Str(s) => Some(s),
            Key::Int(_) => None,
        }
    }
}

/// Where a value was written: file and source range.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Origin {
    pub file: PathBuf,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    pub key: Key,
    pub value: Value,
    /// Location of the key (or of the value when the element has no key).
    pub origin: Option<Origin>,
    /// Set when the element was added inside a branch whose condition could
    /// not be decided statically (e.g. `if (YII_ENV_DEV) { ... }`).
    pub conditional: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PhpArray {
    pub entries: Vec<Entry>,
    /// True when some part of the array could not be evaluated (e.g. a
    /// `require` of a missing file was merged in).
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(PhpArray),
    /// `new Foo(...)`
    Object(String),
    /// `function (): Foo {}` / `fn(): Foo => ...`; holds the declared return type.
    Closure(Option<String>),
    /// `new UnsetArrayValue()`
    Unset,
    /// `new ReplaceArrayValue($value)`
    Replace(Box<Value>),
    Unknown,
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&PhpArray> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    fn truthy(&self) -> Option<bool> {
        match self {
            Value::Null => Some(false),
            Value::Bool(b) => Some(*b),
            Value::Int(i) => Some(*i != 0),
            Value::Str(s) => Some(!(s.is_empty() || s == "0")),
            Value::Array(a) if !a.partial => Some(!a.entries.is_empty()),
            Value::Object(_) | Value::Closure(_) => Some(true),
            _ => None,
        }
    }
}

impl PhpArray {
    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.iter().rev().find(|e| e.key.as_str() == Some(key))
    }

    fn get_mut(&mut self, key: &Key) -> Option<&mut Entry> {
        self.entries.iter_mut().rev().find(|e| &e.key == key)
    }

    fn next_index(&self) -> i64 {
        self.entries
            .iter()
            .filter_map(|e| match e.key {
                Key::Int(i) => Some(i + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            .max(0)
    }

    fn set(&mut self, key: Key, value: Value, origin: Option<Origin>, conditional: bool) {
        if let Some(e) = self.get_mut(&key) {
            e.value = value;
            e.origin = origin.or(e.origin.take());
            e.conditional = conditional;
        } else {
            self.entries.push(Entry { key, value, origin, conditional });
        }
    }

    fn push(&mut self, value: Value, origin: Option<Origin>, conditional: bool) {
        let key = Key::Int(self.next_index());
        self.entries.push(Entry { key, value, origin, conditional });
    }

    fn remove(&mut self, key: &Key) {
        self.entries.retain(|e| &e.key != key);
    }

    /// `ArrayHelper::merge($this, $other)` semantics.
    pub fn merge_yii(&mut self, other: PhpArray) {
        self.partial |= other.partial;
        for entry in other.entries {
            match (&entry.key, entry.value) {
                (Key::Int(_), value) => {
                    if !matches!(value, Value::Unset) {
                        let value = unwrap_replace(value);
                        self.push(value, entry.origin, entry.conditional);
                    }
                }
                (key, Value::Unset) => self.remove(key),
                (key, Value::Replace(v)) => self.set(key.clone(), *v, entry.origin, entry.conditional),
                (key, Value::Array(new_arr)) => {
                    let key = key.clone();
                    match self.get_mut(&key) {
                        Some(existing) if matches!(existing.value, Value::Array(_)) => {
                            if let Value::Array(old) = &mut existing.value {
                                old.merge_yii(new_arr);
                            }
                            existing.conditional |= entry.conditional;
                        }
                        _ => self.set(key, Value::Array(new_arr), entry.origin, entry.conditional),
                    }
                }
                (key, value) => self.set(key.clone(), value, entry.origin, entry.conditional),
            }
        }
    }

    /// `array_merge($this, $other)` semantics (not recursive).
    pub fn merge_plain(&mut self, other: PhpArray) {
        self.partial |= other.partial;
        for entry in other.entries {
            match entry.key {
                Key::Int(_) => self.push(entry.value, entry.origin, entry.conditional),
                key => self.set(key, entry.value, entry.origin, entry.conditional),
            }
        }
    }

    /// `$this + $other` semantics.
    fn union(&mut self, other: PhpArray) {
        self.partial |= other.partial;
        for entry in other.entries {
            if self.get_mut(&entry.key).is_none() {
                self.entries.push(entry);
            }
        }
    }
}

fn unwrap_replace(v: Value) -> Value {
    match v {
        Value::Replace(inner) => *inner,
        other => other,
    }
}

/// A `new X($config)` found while evaluating an entry script.
#[derive(Clone, Debug, Serialize)]
pub struct AppCreation {
    pub class: String,
    pub config: Value,
    pub origin: Origin,
}

/// A `Yii::setAlias('@name', $path)` call.
#[derive(Clone, Debug, Serialize)]
pub struct AliasCall {
    pub name: String,
    pub value: Value,
    pub origin: Origin,
}

/// Everything collected while evaluating one entry point.
#[derive(Debug, Default)]
pub struct EvalOutput {
    pub apps: Vec<AppCreation>,
    pub aliases: Vec<AliasCall>,
    /// Every file that was read or that was looked for (to watch for changes).
    pub dependencies: BTreeSet<PathBuf>,
    /// Files that were required but do not exist.
    pub missing: BTreeSet<PathBuf>,
    /// Which `Yii.php` the entry script loads, if any.
    pub yii_php: Option<PathBuf>,
    pub constants: BTreeMap<String, Value>,
}

pub struct Evaluator {
    pub out: EvalOutput,
    vars: HashMap<String, Value>,
    stack: Vec<PathBuf>,
    conditional: usize,
    /// Files outside this directory are never read.
    boundary: PathBuf,
}

struct FileCtx<'s> {
    path: PathBuf,
    src: &'s str,
    scope: NameScope,
}

enum Flow {
    Normal,
    Return(Value),
}

impl Evaluator {
    pub fn new(boundary: &Path) -> Self {
        Evaluator {
            out: EvalOutput::default(),
            vars: HashMap::new(),
            stack: Vec::new(),
            conditional: 0,
            boundary: normalize(boundary),
        }
    }

    /// Pre-defines a constant (e.g. `YII_ENV` from user settings).
    pub fn define(&mut self, name: &str, value: Value) {
        self.out.constants.insert(name.to_string(), value);
    }

    /// Evaluates a PHP file and returns what it `return`s (or `Null`).
    /// Variables are shared with the caller, as with PHP's `require`.
    pub fn eval_file(&mut self, path: &Path) -> Value {
        let path = normalize(path);
        self.out.dependencies.insert(path.clone());
        if !path.starts_with(&self.boundary) || is_vendor_path(&path) {
            return Value::Unknown;
        }
        if self.stack.len() >= MAX_INCLUDE_DEPTH || self.stack.contains(&path) {
            return Value::Unknown;
        }
        let meta = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => {
                self.out.missing.insert(path);
                return Value::Unknown;
            }
        };
        if meta.len() > MAX_FILE_SIZE {
            return Value::Unknown;
        }
        let Ok(src) = std::fs::read_to_string(&path) else {
            return Value::Unknown;
        };
        self.eval_source(&path, &src)
    }

    /// Evaluates PHP source as if it were the file at `path`.
    pub fn eval_source(&mut self, path: &Path, src: &str) -> Value {
        let Some(tree) = php::parse(src) else {
            return Value::Unknown;
        };
        let ctx = FileCtx { path: path.to_path_buf(), src, scope: NameScope::from_tree(tree.root_node(), src) };
        self.stack.push(path.to_path_buf());
        let result = match self.exec_block(tree.root_node(), &ctx) {
            Flow::Return(v) => v,
            Flow::Normal => Value::Null,
        };
        self.stack.pop();
        result
    }

    /// Evaluates one expression node of an already parsed file.
    pub fn eval_node(&mut self, path: &Path, src: &str, root: Node, node: Node) -> Value {
        let ctx = FileCtx { path: path.to_path_buf(), src, scope: NameScope::from_tree(root, src) };
        self.eval(node, &ctx)
    }

    /// Runs a function or method body (`compound_statement`) and returns
    /// what it returns, e.g. the array of `behaviors()` or `actions()`.
    pub fn eval_body(&mut self, path: &Path, src: &str, scope: &NameScope, body: Node) -> Value {
        let ctx = FileCtx { path: path.to_path_buf(), src, scope: scope.clone() };
        match self.exec_block(body, &ctx) {
            Flow::Return(v) => v,
            Flow::Normal => Value::Null,
        }
    }

    fn exec_block(&mut self, node: Node, ctx: &FileCtx) -> Flow {
        for stmt in php::named_children(node) {
            if let Flow::Return(v) = self.exec_stmt(stmt, ctx) {
                return Flow::Return(v);
            }
        }
        Flow::Normal
    }

    fn exec_stmt(&mut self, node: Node, ctx: &FileCtx) -> Flow {
        match node.kind() {
            "expression_statement" => {
                if let Some(expr) = php::named_children(node).first() {
                    self.eval(*expr, ctx);
                }
                Flow::Normal
            }
            "return_statement" => {
                let v = php::named_children(node).first().map(|e| self.eval(*e, ctx)).unwrap_or(Value::Null);
                // A return inside an undecided branch does not end the file.
                if self.conditional > 0 {
                    Flow::Normal
                } else {
                    Flow::Return(v)
                }
            }
            "compound_statement" | "namespace_definition" => {
                if node.kind() == "namespace_definition" {
                    if let Some(body) = node.child_by_field_name("body") {
                        return self.exec_block(body, ctx);
                    }
                    return Flow::Normal;
                }
                self.exec_block(node, ctx)
            }
            "if_statement" => self.exec_if(node, ctx),
            "try_statement" => {
                if let Some(body) = node.child_by_field_name("body") {
                    return self.exec_block(body, ctx);
                }
                Flow::Normal
            }
            _ => Flow::Normal,
        }
    }

    fn exec_if(&mut self, node: Node, ctx: &FileCtx) -> Flow {
        let cond = node.child_by_field_name("condition").map(|c| self.eval(c, ctx).truthy()).unwrap_or(None);
        let body = node.child_by_field_name("body");
        let mut cursor = node.walk();
        let alternatives: Vec<Node> = node.children_by_field_name("alternative", &mut cursor).collect();
        match cond {
            Some(true) => body.map(|b| self.exec_stmt(b, ctx)).unwrap_or(Flow::Normal),
            Some(false) => {
                for alt in alternatives {
                    if let Flow::Return(v) = self.exec_alternative(alt, ctx) {
                        return Flow::Return(v);
                    }
                }
                Flow::Normal
            }
            None => {
                self.conditional += 1;
                if let Some(b) = body {
                    self.exec_stmt(b, ctx);
                }
                for alt in alternatives {
                    self.exec_alternative(alt, ctx);
                }
                self.conditional -= 1;
                Flow::Normal
            }
        }
    }

    fn exec_alternative(&mut self, alt: Node, ctx: &FileCtx) -> Flow {
        match alt.kind() {
            "else_clause" => alt.child_by_field_name("body").map(|b| self.exec_stmt(b, ctx)).unwrap_or(Flow::Normal),
            "else_if_clause" => {
                // Treat `elseif` as undecided.
                self.conditional += 1;
                if let Some(b) = alt.child_by_field_name("body") {
                    self.exec_stmt(b, ctx);
                }
                self.conditional -= 1;
                Flow::Normal
            }
            _ => Flow::Normal,
        }
    }

    fn origin(&self, node: Node, ctx: &FileCtx) -> Origin {
        Origin { file: ctx.path.clone(), span: span_at(ctx.src, node.start_byte(), node.end_byte()) }
    }

    fn eval(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let src = ctx.src;
        match node.kind() {
            "parenthesized_expression" => {
                php::named_children(node).first().map(|n| self.eval(*n, ctx)).unwrap_or(Value::Unknown)
            }
            "string" | "encapsed_string" => php::string_value(node, src).map(Value::Str).unwrap_or(Value::Unknown),
            "integer" => parse_int(php::text(node, src)).map(Value::Int).unwrap_or(Value::Unknown),
            "float" => php::text(node, src).replace('_', "").parse().map(Value::Float).unwrap_or(Value::Unknown),
            "boolean" => Value::Bool(php::text(node, src).eq_ignore_ascii_case("true")),
            "null" => Value::Null,
            "name" => self.eval_name(php::text(node, src), ctx),
            "qualified_name" => self.eval_name(php::text(node, src), ctx),
            "variable_name" => {
                let name = php::text(node, src).trim_start_matches('$');
                self.vars.get(name).cloned().unwrap_or(Value::Unknown)
            }
            "array_creation_expression" => self.eval_array(node, ctx),
            "class_constant_access_expression" => {
                let parts = php::named_children(node);
                if parts.len() == 2 && php::text(parts[1], src).eq_ignore_ascii_case("class") {
                    let written = php::text(parts[0], src);
                    if written.starts_with('$') {
                        return Value::Unknown;
                    }
                    return Value::Str(ctx.scope.resolve_class(written));
                }
                Value::Unknown
            }
            "binary_expression" => self.eval_binary(node, ctx),
            "unary_op_expression" => {
                let t = php::text(node, src).trim_start();
                let inner = php::named_children(node);
                if t.starts_with('!') {
                    if let Some(n) = inner.first() {
                        if let Some(b) = self.eval(*n, ctx).truthy() {
                            return Value::Bool(!b);
                        }
                    }
                }
                Value::Unknown
            }
            "conditional_expression" => {
                let cond = node.child_by_field_name("condition").map(|c| self.eval(c, ctx).truthy());
                let body = node.child_by_field_name("body");
                let alt = node.child_by_field_name("alternative");
                match cond.flatten() {
                    Some(true) => body.map(|b| self.eval(b, ctx)).unwrap_or(Value::Unknown),
                    Some(false) => alt.map(|a| self.eval(a, ctx)).unwrap_or(Value::Unknown),
                    None => Value::Unknown,
                }
            }
            "assignment_expression" => self.eval_assignment(node, ctx),
            "require_expression" | "require_once_expression" | "include_expression" | "include_once_expression" => {
                self.eval_include(node, ctx)
            }
            "function_call_expression" => self.eval_function_call(node, ctx),
            "scoped_call_expression" => self.eval_static_call(node, ctx),
            "object_creation_expression" => self.eval_new(node, ctx),
            "member_call_expression" => {
                // Evaluate the object for side effects, e.g. `(new Application($config))->run()`.
                if let Some(obj) = node.child_by_field_name("object") {
                    self.eval(obj, ctx);
                }
                Value::Unknown
            }
            "anonymous_function" | "arrow_function" | "anonymous_function_creation_expression" => {
                let ret = node.child_by_field_name("return_type").map(|t| type_name(t, ctx));
                Value::Closure(ret.flatten())
            }
            "subscript_expression" => {
                let parts = php::named_children(node);
                let (Some(base), Some(index)) = (parts.first(), parts.get(1)) else {
                    return Value::Unknown;
                };
                let base = self.eval(*base, ctx);
                let key = self.eval(*index, ctx);
                match (base, to_key(&key)) {
                    (Value::Array(arr), Some(k)) => arr.get_mut_clone(&k).unwrap_or(Value::Unknown),
                    _ => Value::Unknown,
                }
            }
            _ => Value::Unknown,
        }
    }

    fn eval_name(&mut self, written: &str, ctx: &FileCtx) -> Value {
        let name = written.trim_start_matches('\\');
        match name {
            "__DIR__" => Value::Str(ctx.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()),
            "__FILE__" => Value::Str(ctx.path.to_string_lossy().into_owned()),
            "DIRECTORY_SEPARATOR" => Value::Str("/".into()),
            _ if name.eq_ignore_ascii_case("true") => Value::Bool(true),
            _ if name.eq_ignore_ascii_case("false") => Value::Bool(false),
            _ if name.eq_ignore_ascii_case("null") => Value::Null,
            _ => self.out.constants.get(name).cloned().unwrap_or(Value::Unknown),
        }
    }

    fn eval_array(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let mut arr = PhpArray::default();
        for el in php::named_children(node) {
            if el.kind() != "array_element_initializer" {
                continue;
            }
            let parts = php::named_children(el);
            let el_text = php::text(el, ctx.src);
            if el_text.trim_start().starts_with("...") {
                if let Some(p) = parts.first() {
                    match self.eval(*p, ctx) {
                        Value::Array(other) => {
                            for e in other.entries {
                                arr.push(e.value, e.origin, e.conditional);
                            }
                        }
                        _ => arr.partial = true,
                    }
                }
                continue;
            }
            let conditional = self.conditional > 0;
            match parts.as_slice() {
                [value] => {
                    let v = self.eval(*value, ctx);
                    let origin = self.origin(*value, ctx);
                    arr.push(v, Some(origin), conditional);
                }
                [key, value] => {
                    let k = self.eval(*key, ctx);
                    let v = self.eval(*value, ctx);
                    let origin = self.origin(*key, ctx);
                    match to_key(&k) {
                        Some(k) => arr.set(k, v, Some(origin), conditional),
                        None => arr.partial = true,
                    }
                }
                _ => arr.partial = true,
            }
        }
        Value::Array(arr)
    }

    fn eval_binary(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let op = node
            .child_by_field_name("operator")
            .map(|o| php::text(o, ctx.src).to_ascii_lowercase())
            .unwrap_or_default();
        let (Some(l), Some(r)) = (node.child_by_field_name("left"), node.child_by_field_name("right")) else {
            return Value::Unknown;
        };
        match op.as_str() {
            "or" | "||" => {
                let left = self.eval(l, ctx).truthy();
                if left == Some(true) {
                    return Value::Bool(true);
                }
                let right = self.eval(r, ctx).truthy();
                match (left, right) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Unknown,
                }
            }
            "and" | "&&" => {
                let left = self.eval(l, ctx).truthy();
                if left == Some(false) {
                    return Value::Bool(false);
                }
                let right = self.eval(r, ctx).truthy();
                match (left, right) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Unknown,
                }
            }
            "." => {
                let left = self.eval(l, ctx);
                let right = self.eval(r, ctx);
                match (scalar_string(&left), scalar_string(&right)) {
                    (Some(a), Some(b)) => Value::Str(a + &b),
                    _ => Value::Unknown,
                }
            }
            "+" => match (self.eval(l, ctx), self.eval(r, ctx)) {
                (Value::Array(mut a), Value::Array(b)) => {
                    a.union(b);
                    Value::Array(a)
                }
                (Value::Int(a), Value::Int(b)) => Value::Int(a.wrapping_add(b)),
                _ => Value::Unknown,
            },
            "??" => match self.eval(l, ctx) {
                Value::Unknown | Value::Null => self.eval(r, ctx),
                v => v,
            },
            "===" | "==" | "!==" | "!=" => {
                let a = self.eval(l, ctx);
                let b = self.eval(r, ctx);
                let eq = match (&a, &b) {
                    (Value::Str(x), Value::Str(y)) => Some(x == y),
                    (Value::Bool(x), Value::Bool(y)) => Some(x == y),
                    (Value::Int(x), Value::Int(y)) => Some(x == y),
                    (Value::Null, Value::Null) => Some(true),
                    _ => None,
                };
                match eq {
                    Some(e) if op.starts_with('!') => Value::Bool(!e),
                    Some(e) => Value::Bool(e),
                    None => Value::Unknown,
                }
            }
            _ => {
                self.eval(l, ctx);
                self.eval(r, ctx);
                Value::Unknown
            }
        }
    }

    fn eval_assignment(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let (Some(left), Some(right)) = (node.child_by_field_name("left"), node.child_by_field_name("right")) else {
            return Value::Unknown;
        };
        let value = self.eval(right, ctx);
        let origin = self.origin(left, ctx);
        // Collect the access path: $var['a']['b'][] = value
        let mut path: Vec<Option<Key>> = Vec::new();
        let mut cur = left;
        loop {
            match cur.kind() {
                "variable_name" => break,
                "subscript_expression" => {
                    let parts = php::named_children(cur);
                    let Some(base) = parts.first() else {
                        return value;
                    };
                    match parts.get(1) {
                        Some(idx) => {
                            let k = self.eval(*idx, ctx);
                            match to_key(&k) {
                                Some(k) => path.push(Some(k)),
                                None => return value,
                            }
                        }
                        None => path.push(None), // `[]`
                    }
                    cur = *base;
                }
                _ => return value,
            }
        }
        let var = php::text(cur, ctx.src).trim_start_matches('$').to_string();
        path.reverse();
        let conditional = self.conditional > 0;
        if path.is_empty() {
            if conditional {
                // An undecided assignment: keep what we can by merging into
                // an existing array, so neither branch is lost.
                match (self.vars.get_mut(&var), value.clone()) {
                    (Some(Value::Array(old)), Value::Array(mut new)) => {
                        mark_conditional(&mut new);
                        old.merge_plain(new);
                    }
                    (Some(_), _) => {
                        self.vars.insert(var, Value::Unknown);
                    }
                    (None, v) => {
                        self.vars.insert(var, v);
                    }
                }
            } else {
                self.vars.insert(var, value.clone());
            }
            return value;
        }
        let slot = self.vars.entry(var).or_insert_with(|| Value::Array(PhpArray::default()));
        assign_path(slot, &path, value.clone(), Some(origin), conditional);
        value
    }

    fn eval_include(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let Some(arg) = php::named_children(node).first().copied() else {
            return Value::Unknown;
        };
        let Some(raw) = scalar_string(&self.eval(arg, ctx)) else {
            return Value::Unknown;
        };
        let mut target = PathBuf::from(&raw);
        if target.is_relative() {
            target = ctx.path.parent().unwrap_or(Path::new("")).join(target);
        }
        let target = normalize(&target);
        let s = target.to_string_lossy().replace('\\', "/");
        if s.ends_with("yiisoft/yii2/Yii.php") || s.ends_with("/Yii.php") {
            self.out.yii_php = Some(target.clone());
            self.out.dependencies.insert(target);
            return Value::Bool(true);
        }
        self.eval_file(&target)
    }

    fn eval_args<'t>(&mut self, node: Node<'t>, ctx: &FileCtx) -> Vec<(Value, Node<'t>)> {
        let mut out = Vec::new();
        if let Some(args) = node.child_by_field_name("arguments") {
            for a in php::named_children(args) {
                let inner = php::named_children(a).last().copied().unwrap_or(a);
                let v = self.eval(inner, ctx);
                out.push((v, inner));
            }
        }
        out
    }

    fn eval_function_call(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let name = node
            .child_by_field_name("function")
            .map(|f| php::text(f, ctx.src).trim_start_matches('\\').to_ascii_lowercase())
            .unwrap_or_default();
        let args: Vec<Value> = self.eval_args(node, ctx).into_iter().map(|(v, _)| v).collect();
        match name.as_str() {
            "dirname" => {
                let levels = match args.get(1) {
                    Some(Value::Int(n)) if *n >= 1 => *n as usize,
                    Some(_) => return Value::Unknown,
                    None => 1,
                };
                match args.first().and_then(scalar_string) {
                    Some(p) => {
                        let mut path = PathBuf::from(p);
                        for _ in 0..levels {
                            path = path.parent().map(Path::to_path_buf).unwrap_or(path);
                        }
                        Value::Str(path.to_string_lossy().into_owned())
                    }
                    None => Value::Unknown,
                }
            }
            "realpath" => match args.first().and_then(scalar_string) {
                Some(p) => Value::Str(normalize(Path::new(&p)).to_string_lossy().into_owned()),
                None => Value::Unknown,
            },
            "define" => {
                if let (Some(Value::Str(n)), Some(v)) = (args.first(), args.get(1)) {
                    if self.conditional == 0 && !self.out.constants.contains_key(n) {
                        self.out.constants.insert(n.clone(), v.clone());
                    }
                }
                Value::Bool(true)
            }
            "defined" => match args.first() {
                Some(Value::Str(n)) => Value::Bool(self.out.constants.contains_key(n)),
                _ => Value::Unknown,
            },
            "array_merge" => merge_all(args, false),
            "array_merge_recursive" | "array_replace_recursive" => merge_all(args, true),
            _ => Value::Unknown,
        }
    }

    fn eval_static_call(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let scope = node.child_by_field_name("scope").map(|s| php::text(s, ctx.src)).unwrap_or_default();
        if scope.starts_with('$') {
            return Value::Unknown;
        }
        let class = ctx.scope.resolve_class(scope);
        let method =
            node.child_by_field_name("name").map(|n| php::text(n, ctx.src).to_ascii_lowercase()).unwrap_or_default();
        let args = self.eval_args(node, ctx);
        match (class.as_str(), method.as_str()) {
            ("yii\\helpers\\ArrayHelper" | "yii\\helpers\\BaseArrayHelper", "merge") => {
                merge_all(args.into_iter().map(|(v, _)| v).collect(), true)
            }
            ("Yii" | "yii\\BaseYii", "setalias") => {
                if let (Some((Value::Str(name), name_node)), Some((value, _))) = (args.first(), args.get(1)) {
                    let origin = self.origin(*name_node, ctx);
                    self.out.aliases.push(AliasCall { name: name.clone(), value: value.clone(), origin });
                }
                Value::Null
            }
            ("Yii" | "yii\\BaseYii", "getalias") => match args.first().map(|(v, _)| v) {
                Some(Value::Str(a)) => {
                    let (head, tail) = match a.find('/') {
                        Some(i) => (&a[..i], &a[i..]),
                        None => (a.as_str(), ""),
                    };
                    self.out
                        .aliases
                        .iter()
                        .rev()
                        .find(|c| c.name == head)
                        .and_then(|c| scalar_string(&c.value))
                        .map(|base| Value::Str(base + tail))
                        .unwrap_or(Value::Unknown)
                }
                _ => Value::Unknown,
            },
            _ => Value::Unknown,
        }
    }

    fn eval_new(&mut self, node: Node, ctx: &FileCtx) -> Value {
        let parts = php::named_children(node);
        let Some(class_node) = parts.iter().find(|n| matches!(n.kind(), "name" | "qualified_name")) else {
            // `new $class`, anonymous classes...
            for p in &parts {
                if p.kind() == "arguments" {
                    for a in php::named_children(*p) {
                        self.eval(a, ctx);
                    }
                }
            }
            return Value::Unknown;
        };
        let class = ctx.scope.resolve_class(php::text(*class_node, ctx.src));
        let mut args = Vec::new();
        if let Some(arg_list) = parts.iter().find(|n| n.kind() == "arguments") {
            for a in php::named_children(*arg_list) {
                let inner = php::named_children(a).last().copied().unwrap_or(a);
                args.push(self.eval(inner, ctx));
            }
        }
        let short = class.rsplit('\\').next().unwrap_or(&class);
        match short {
            "UnsetArrayValue" if class.starts_with("yii\\") || !class.contains('\\') => return Value::Unset,
            "ReplaceArrayValue" if class.starts_with("yii\\") || !class.contains('\\') => {
                return Value::Replace(Box::new(args.into_iter().next().unwrap_or(Value::Unknown)))
            }
            _ => {}
        }
        if let Some(Value::Array(cfg)) = args.first() {
            let looks_like_app =
                short.ends_with("Application") || (cfg.get("basePath").is_some() && cfg.get("id").is_some());
            if looks_like_app {
                let origin = self.origin(node, ctx);
                self.out.apps.push(AppCreation { class: class.clone(), config: Value::Array(cfg.clone()), origin });
            }
        }
        Value::Object(class)
    }
}

impl PhpArray {
    fn get_mut_clone(&self, key: &Key) -> Option<Value> {
        self.entries.iter().rev().find(|e| &e.key == key).map(|e| e.value.clone())
    }
}

fn mark_conditional(arr: &mut PhpArray) {
    for e in &mut arr.entries {
        e.conditional = true;
        if let Value::Array(inner) = &mut e.value {
            mark_conditional(inner);
        }
    }
}

fn assign_path(slot: &mut Value, path: &[Option<Key>], value: Value, origin: Option<Origin>, conditional: bool) {
    if !matches!(slot, Value::Array(_)) {
        if matches!(slot, Value::Unknown) {
            // We don't know what was here; keep the new key, but mark partial.
            *slot = Value::Array(PhpArray { partial: true, ..Default::default() });
        } else {
            *slot = Value::Array(PhpArray::default());
        }
    }
    let Value::Array(arr) = slot else { return };
    let (first, rest) = (&path[0], &path[1..]);
    if rest.is_empty() {
        match first {
            Some(k) => arr.set(k.clone(), value, origin, conditional),
            None => arr.push(value, origin, conditional),
        }
        return;
    }
    let key = match first {
        Some(k) => k.clone(),
        None => {
            let k = Key::Int(arr.next_index());
            arr.push(Value::Array(PhpArray::default()), origin.clone(), conditional);
            k
        }
    };
    if arr.get_mut(&key).is_none() {
        arr.set(key.clone(), Value::Array(PhpArray::default()), origin.clone(), conditional);
    }
    let entry = arr.get_mut(&key).unwrap();
    entry.conditional |= conditional;
    assign_path(&mut entry.value, rest, value, origin, conditional);
}

fn merge_all(args: Vec<Value>, recursive: bool) -> Value {
    let mut result = PhpArray::default();
    for a in args {
        match a {
            Value::Array(arr) => {
                if recursive {
                    result.merge_yii(arr)
                } else {
                    result.merge_plain(arr)
                }
            }
            _ => result.partial = true,
        }
    }
    Value::Array(result)
}

fn to_key(v: &Value) -> Option<Key> {
    match v {
        Value::Int(i) => Some(Key::Int(*i)),
        Value::Str(s) => {
            // PHP casts decimal integer strings to int keys.
            if let Ok(i) = s.parse::<i64>() {
                if i.to_string() == *s {
                    return Some(Key::Int(i));
                }
            }
            Some(Key::Str(s.clone()))
        }
        Value::Bool(b) => Some(Key::Int(*b as i64)),
        Value::Null => Some(Key::Str(String::new())),
        _ => None,
    }
}

fn scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.clone()),
        Value::Int(i) => Some(i.to_string()),
        _ => None,
    }
}

fn parse_int(t: &str) -> Option<i64> {
    let t = t.replace('_', "");
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).ok()
    } else if let Some(b) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        i64::from_str_radix(b, 2).ok()
    } else {
        t.parse().ok()
    }
}

fn type_name(node: Node, ctx: &FileCtx) -> Option<String> {
    // Only a single named type is useful (`Foo`, `?Foo`); unions are ambiguous.
    let t = php::text(node, ctx.src).trim().trim_start_matches('?').to_string();
    if t.is_empty() || t.contains(['|', '&']) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "mixed"
            | "object"
            | "array"
            | "callable"
            | "void"
            | "null"
            | "static"
            | "self"
            | "string"
            | "int"
            | "bool"
            | "float"
            | "iterable"
    ) {
        return None;
    }
    Some(ctx.scope.resolve_class(&t))
}

/// Lexically normalizes a path (`a/b/../c` -> `a/c`) without touching the disk.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn is_vendor_path(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::Normal(n) if n == "vendor" || n == "node_modules"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(src: &str) -> (Value, EvalOutput) {
        let mut ev = Evaluator::new(Path::new("/proj"));
        let v = ev.eval_source(Path::new("/proj/config/web.php"), src);
        (v, ev.out)
    }

    fn get<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Entry> {
        let mut cur = v;
        let mut entry = None;
        for p in path {
            let e = cur.as_array()?.get(p)?;
            cur = &e.value;
            entry = Some(e);
        }
        entry
    }

    #[test]
    fn evaluates_basic_config() {
        let (v, _) = eval(
            r#"<?php
use yii\caching\FileCache;
$config = [
    'id' => 'basic',
    'basePath' => dirname(__DIR__),
    'components' => [
        'cache' => ['class' => FileCache::class],
        'mailer' => 'yii\symfonymailer\Mailer',
        'factory' => function (): \app\Foo { return new \app\Foo(); },
        'logger' => new \app\Logger(),
    ],
];
if (YII_ENV_DEV) {
    $config['bootstrap'][] = 'debug';
    $config['modules']['debug'] = ['class' => 'yii\debug\Module'];
}
return $config;
"#,
        );
        assert_eq!(get(&v, &["basePath"]).unwrap().value, Value::Str("/proj".into()));
        assert_eq!(
            get(&v, &["components", "cache", "class"]).unwrap().value,
            Value::Str("yii\\caching\\FileCache".into())
        );
        assert_eq!(get(&v, &["components", "factory"]).unwrap().value, Value::Closure(Some("app\\Foo".into())));
        assert_eq!(get(&v, &["components", "logger"]).unwrap().value, Value::Object("app\\Logger".into()));
        let debug = get(&v, &["modules", "debug"]).unwrap();
        assert!(debug.conditional);
        let cache = get(&v, &["components", "cache"]).unwrap();
        assert!(!cache.conditional);
        assert_eq!(cache.origin.as_ref().unwrap().span.start.line, 6);
    }

    #[test]
    fn yii_merge_semantics() {
        let (v, _) = eval(
            r#"<?php
use yii\helpers\ArrayHelper;
use yii\helpers\UnsetArrayValue;
use yii\helpers\ReplaceArrayValue;
return ArrayHelper::merge(
    ['components' => ['a' => ['class' => 'A', 'x' => 1], 'b' => 'B', 'c' => ['k' => [1, 2]]], 'list' => [1]],
    ['components' => ['a' => ['x' => 2], 'b' => new UnsetArrayValue(), 'c' => ['k' => new ReplaceArrayValue([3])]], 'list' => [2]]
);
"#,
        );
        assert_eq!(get(&v, &["components", "a", "class"]).unwrap().value, Value::Str("A".into()));
        assert_eq!(get(&v, &["components", "a", "x"]).unwrap().value, Value::Int(2));
        assert!(get(&v, &["components", "b"]).is_none());
        let k = get(&v, &["components", "c", "k"]).unwrap().value.as_array().unwrap();
        assert_eq!(k.entries.len(), 1);
        assert_eq!(get(&v, &["list"]).unwrap().value.as_array().unwrap().entries.len(), 2);
    }

    #[test]
    fn collects_aliases_and_constants() {
        let (_, out) = eval(
            r#"<?php
defined('YII_DEBUG') or define('YII_DEBUG', true);
defined('YII_ENV') or define('YII_ENV', 'dev');
Yii::setAlias('@common', dirname(__DIR__));
Yii::setAlias('@frontend', dirname(dirname(__DIR__)) . '/frontend');
"#,
        );
        assert_eq!(out.constants.get("YII_ENV"), Some(&Value::Str("dev".into())));
        assert_eq!(out.aliases.len(), 2);
        assert_eq!(out.aliases[0].value, Value::Str("/proj".into()));
        let fe = out.aliases[1].value.as_str().unwrap();
        assert_eq!(normalize(Path::new(fe)), PathBuf::from("/frontend"));
    }

    #[test]
    fn records_application_creation() {
        let (_, out) = eval(
            r#"<?php
require __DIR__ . '/../vendor/autoload.php';
require __DIR__ . '/../vendor/yiisoft/yii2/Yii.php';
$config = ['id' => 'x', 'basePath' => __DIR__];
(new yii\web\Application($config))->run();
"#,
        );
        assert_eq!(out.apps.len(), 1);
        assert_eq!(out.apps[0].class, "yii\\web\\Application");
        assert_eq!(out.yii_php, Some(PathBuf::from("/proj/vendor/yiisoft/yii2/Yii.php")));
    }

    #[test]
    fn unknown_parts_do_not_break_the_rest() {
        let (v, _) = eval(
            r#"<?php
return [
    'components' => [
        'db' => ['class' => 'yii\db\Connection', 'dsn' => getenv('DB_DSN')],
        'redis' => ['class' => $redisClass],
    ],
];
"#,
        );
        assert_eq!(get(&v, &["components", "db", "class"]).unwrap().value, Value::Str("yii\\db\\Connection".into()));
        assert_eq!(get(&v, &["components", "db", "dsn"]).unwrap().value, Value::Unknown);
        assert_eq!(get(&v, &["components", "redis", "class"]).unwrap().value, Value::Unknown);
    }
}
