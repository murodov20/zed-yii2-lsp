//! Models and ActiveRecord: attribute names (from migrations, public
//! properties and `@property` tags), relations and getters. Used in
//! `rules()`, `attributeLabels()`, `scenarios()`, `$form->field($model, ...)`,
//! `Html::active*()`, query conditions, `with()`, `DetailView` / `GridView`
//! and for `$model->` completion of members a PHP server can't see.

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::eval::Value;
use crate::feat::infer;
use crate::index::{ClassIndex, Visibility};
use crate::php;
use crate::project::Root;
use crate::schema::{self, Table};
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::{span_at, Span};
use std::collections::BTreeMap;
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrSource {
    Column,
    Property,
    DocProperty,
    Relation,
    Getter,
}

#[derive(Clone, Debug)]
pub struct Attr {
    pub name: String,
    pub ty: Option<String>,
    pub source: AttrSource,
    pub target: Option<Target>,
    pub doc: String,
}

/// Tables from all migrations of the root, replayed in name order.
pub fn tables(root: &Root) -> BTreeMap<String, Table> {
    let mut migrations: Vec<_> = root
        .index
        .user_classes()
        .into_iter()
        .filter(|c| !c.schema_ops.is_empty())
        .filter(|c| {
            let s = c.short_name();
            s.starts_with(['m', 'M']) && s[1..].starts_with(|ch: char| ch.is_ascii_digit())
                || root.index.is_a(&c.name, "yii\\db\\Migration")
        })
        .collect();
    migrations.sort_by_key(|c| c.short_name().to_ascii_lowercase());
    let prefix = table_prefix(root);
    schema::replay(migrations.iter().map(|c| (&c.file, c.schema_ops.as_slice())), &prefix)
}

fn table_prefix(root: &Root) -> String {
    for app in &root.apps {
        let p = app
            .config
            .get("components")
            .and_then(|c| c.value.as_array())
            .and_then(|c| c.get("db"))
            .and_then(|d| d.value.as_array())
            .and_then(|d| d.get("tablePrefix"))
            .and_then(|t| t.value.as_str());
        if let Some(p) = p {
            return p.to_string();
        }
    }
    String::new()
}

pub fn is_model(index: &ClassIndex, class: &str) -> bool {
    index.is_a(class, "yii\\base\\Model")
}

pub fn is_active_record(index: &ClassIndex, class: &str) -> bool {
    index.is_a(class, "yii\\db\\BaseActiveRecord")
}

/// The table an ActiveRecord class maps to (bare name), from `tableName()`
/// or Yii's default (`PostComment` -> `post_comment`).
pub fn table_name(root: &Root, class: &str) -> Option<String> {
    let prefix = table_prefix(root);
    for c in root.index.hierarchy(class) {
        if c.vendor {
            break;
        }
        if let Some(m) = c.method("tableName") {
            return match &m.returns {
                Some(Value::Str(s)) => Some(schema::normalize_table(s, &prefix)),
                _ => None,
            };
        }
    }
    let short = class.rsplit('\\').next()?;
    Some(schema::camel2id(short, '_'))
}

fn lcfirst(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_ascii_lowercase().to_string() + c.as_str()).unwrap_or_default()
}

/// What we know about the members of a model class.
pub struct ModelInfo {
    pub class: String,
    pub attrs: Vec<Attr>,
    /// We know every attribute (table found, no dynamic `attributes()`).
    pub complete: bool,
    pub table: Option<String>,
}

impl ModelInfo {
    pub fn get(&self, name: &str) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.name == name)
    }

    pub fn attributes(&self) -> impl Iterator<Item = &Attr> {
        self.attrs
            .iter()
            .filter(|a| matches!(a.source, AttrSource::Column | AttrSource::Property | AttrSource::DocProperty))
    }

    pub fn relations(&self) -> impl Iterator<Item = &Attr> {
        self.attrs.iter().filter(|a| a.source == AttrSource::Relation)
    }
}

pub fn model_info(root: &Root, class: &str) -> Option<ModelInfo> {
    let index = &root.index;
    if !is_model(index, class) {
        return None;
    }
    let mut attrs: Vec<Attr> = vec![];
    let mut complete = chain_known(index, class);
    let push = |attrs: &mut Vec<Attr>, a: Attr| {
        if !attrs.iter().any(|x| x.name == a.name) {
            attrs.push(a);
        }
    };
    let mut table = None;
    if is_active_record(index, class) {
        let mut custom_attributes = false;
        for c in index.hierarchy(class).iter().filter(|c| !c.vendor) {
            if let Some(m) = c.method("attributes") {
                custom_attributes = true;
                match &m.returns {
                    Some(Value::Array(a)) if !a.partial => {
                        for e in &a.entries {
                            if let Some(n) = e.value.as_str() {
                                push(
                                    &mut attrs,
                                    Attr {
                                        name: n.to_string(),
                                        ty: None,
                                        source: AttrSource::Column,
                                        target: e.origin.as_ref().map(Target::from),
                                        doc: String::new(),
                                    },
                                );
                            }
                        }
                    }
                    _ => complete = false,
                }
                break;
            }
        }
        if !custom_attributes {
            table = table_name(root, class);
            let tables = tables(root);
            match table.as_ref().and_then(|t| tables.get(t)) {
                Some(t) => {
                    for col in &t.columns {
                        let ty = format!("{}{}", col.php_type, if col.nullable { "|null" } else { "" });
                        let mut doc =
                            format!("column `{}` {}", col.name, if col.db_type.is_empty() { "" } else { &col.db_type });
                        if let Some(cm) = &col.comment {
                            doc.push_str(&format!(" — {cm}"));
                        }
                        push(
                            &mut attrs,
                            Attr {
                                name: col.name.clone(),
                                ty: Some(ty),
                                source: AttrSource::Column,
                                target: t.file.clone().map(|f| Target { path: f, span: Some(col.span) }),
                                doc,
                            },
                        );
                    }
                }
                None => complete = false,
            }
        }
    }
    for c in index.hierarchy(class) {
        if c.vendor {
            continue;
        }
        for p in &c.props {
            if !p.is_static && p.visibility == Visibility::Public {
                push(
                    &mut attrs,
                    Attr {
                        name: p.name.clone(),
                        ty: p.ty.clone(),
                        source: AttrSource::Property,
                        target: Some(Target::at(c.file.clone(), p.span)),
                        doc: p.doc.clone(),
                    },
                );
            }
        }
    }
    for c in index.hierarchy(class) {
        if c.vendor {
            continue;
        }
        for m in &c.methods {
            let Some(rest) = m.name.strip_prefix("get") else { continue };
            if rest.is_empty() || !rest.starts_with(|ch: char| ch.is_ascii_uppercase()) || m.is_static {
                continue;
            }
            if m.params.iter().any(|p| !p.has_default) {
                continue;
            }
            let name = lcfirst(rest);
            let target = Some(Target::at(c.file.clone(), m.span));
            match &m.relation {
                Some(rel) => {
                    let cls = rel.class.clone().unwrap_or_else(|| "?".into());
                    push(
                        &mut attrs,
                        Attr {
                            name,
                            ty: Some(format!("\\{cls}{}", if rel.many { "[]" } else { "|null" })),
                            source: AttrSource::Relation,
                            target,
                            doc: format!("{} relation to `\\{cls}`", if rel.many { "has-many" } else { "has-one" }),
                        },
                    );
                }
                None if m.visibility == Visibility::Public => push(
                    &mut attrs,
                    Attr {
                        name,
                        ty: m.ret.clone(),
                        source: AttrSource::Getter,
                        target,
                        doc: format!("getter `{}()`", m.name),
                    },
                ),
                None => {}
            }
        }
        for d in &c.doc_props {
            push(
                &mut attrs,
                Attr {
                    name: d.name.clone(),
                    ty: d.ty.clone(),
                    source: AttrSource::DocProperty,
                    target: Some(Target::at(c.file.clone(), c.span)),
                    doc: d.description.clone(),
                },
            );
        }
    }
    Some(ModelInfo { class: class.to_string(), attrs, complete, table })
}

// ---------------------------------------------------------------------------
// Where attribute names are written

#[derive(Clone, Debug, PartialEq)]
pub enum Want {
    Attribute,
    Relation,
    Validator,
    Scenario,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AttrRef {
    pub class: String,
    pub want: Want,
    /// `'title:ntext'` in DetailView/GridView: only text before `:` counts.
    pub formatted: bool,
    /// Diagnostics are allowed here.
    pub strict: bool,
}

const MODEL_ATTR_METHODS: &[&str] = &[
    "getattributelabel",
    "getattributehint",
    "haserrors",
    "geterrors",
    "getfirsterror",
    "adderror",
    "clearerrors",
    "isattributechanged",
    "getoldattribute",
    "setoldattribute",
    "setattribute",
    "getattribute",
    "hasattribute",
    "isattributerequired",
    "isattributesafe",
    "isattributeactive",
    "markattributedirty",
];

const RELATION_METHODS: &[&str] =
    &["getrelation", "isrelationpopulated", "populaterelation", "link", "unlink", "unlinkall"];

const CONDITION_METHODS: &[&str] = &[
    "where",
    "andwhere",
    "orwhere",
    "filterwhere",
    "andfilterwhere",
    "orfilterwhere",
    "andonCondition",
    "oncondition",
];

fn class_of_this(ctx: &Ctx, node: Node) -> Option<String> {
    let c = syntax::enclosing_class(node)?;
    syntax::class_fqcn(c, ctx.src, &ctx.scope)
}

fn model_arg(ctx: &Ctx, call: &syntax::Call, i: usize) -> Option<String> {
    let n = call.args.get(i).copied().and_then(syntax::arg_value)?;
    let cls = infer::model_class(ctx, n)?;
    is_model(ctx.index, &cls).then_some(cls)
}

fn receiver_ty(ctx: &Ctx, call: &syntax::Call) -> Option<infer::Ty> {
    infer::type_of(ctx, call.receiver_node?)
}

/// The value node of `key` in an array literal.
fn array_value<'t>(arr: Node<'t>, key: &str, src: &str) -> Option<Node<'t>> {
    for el in php::named_children(arr) {
        let kids = php::named_children(el);
        if kids.len() >= 2 && php::string_value(kids[0], src).as_deref() == Some(key) {
            return Some(kids[1]);
        }
    }
    None
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<AttrRef> {
    let n = sc.slots.len();
    let attr = |class: String, strict: bool| Some(AttrRef { class, want: Want::Attribute, formatted: false, strict });
    match &sc.place {
        Place::Return { function: Some(f) } => {
            let fname = syntax::function_name(*f, ctx.src)?.to_ascii_lowercase();
            let class = class_of_this(ctx, *f)?;
            if !is_model(ctx.index, &class) {
                return None;
            }
            match fname.as_str() {
                "rules" if n >= 2 => {
                    let rule = &sc.slots[n - 1];
                    let in_rule = &sc.slots[n - 2];
                    if rule.key.is_some() {
                        return None;
                    }
                    if n == 2 && !in_rule.is_key && in_rule.key.is_none() {
                        return match in_rule.index {
                            0 => attr(class, true),
                            1 => Some(AttrRef { class, want: Want::Validator, formatted: false, strict: false }),
                            _ => None,
                        };
                    }
                    if n == 2 && !in_rule.is_key {
                        return match in_rule.key.as_deref() {
                            Some("targetAttribute" | "compareAttribute") => attr(class, false),
                            Some("on" | "except") => {
                                Some(AttrRef { class, want: Want::Scenario, formatted: false, strict: false })
                            }
                            _ => None,
                        };
                    }
                    if n == 3
                        && in_rule.index == 0
                        && in_rule.key.is_none()
                        && !sc.slots[0].is_key
                        && sc.slots[0].key.is_none()
                    {
                        return attr(class, true);
                    }
                    if n == 3 && matches!(in_rule.key.as_deref(), Some("on" | "except")) {
                        return Some(AttrRef { class, want: Want::Scenario, formatted: false, strict: false });
                    }
                    None
                }
                "attributelabels" | "attributehints" if n == 1 && sc.slots[0].is_key => attr(class, true),
                "scenarios" if n == 2 && sc.slots[0].key.is_none() && !sc.slots[0].is_key => attr(class, true),
                _ => None,
            }
        }
        Place::Arg(call) => {
            let name = call.name.to_ascii_lowercase();
            // $form->field($model, 'attr'), Html::activeTextInput($model, 'attr'), Html::error($model, 'attr')
            if n == 0 && call.arg_index == 1 {
                let html = call.kind == CallKind::Static
                    && call.class.as_deref().map(|c| c.ends_with("Html")).unwrap_or(false)
                    && (name.starts_with("active")
                        || matches!(
                            name.as_str(),
                            "error" | "getinputid" | "getinputname" | "getattributevalue" | "getattributename"
                        ));
                let field = call.kind == CallKind::Method && name == "field";
                if html || field {
                    return attr(model_arg(ctx, call, 0)?, true);
                }
            }
            if call.kind == CallKind::Method {
                // $model->getAttributeLabel('x'), $model->validate(['a'])
                if call.arg_index == 0 && (n == 0 || (n == 1 && !sc.slots[0].is_key)) {
                    let rt = receiver_ty(ctx, call);
                    if let Some(t) = rt.as_ref().filter(|t| !t.many && !t.query) {
                        if is_model(ctx.index, &t.class) {
                            if n == 0 && MODEL_ATTR_METHODS.contains(&name.as_str()) {
                                return attr(t.class.clone(), true);
                            }
                            if n == 1 && name == "validate" {
                                return attr(t.class.clone(), true);
                            }
                            if n == 0 && RELATION_METHODS.contains(&name.as_str()) {
                                return Some(AttrRef {
                                    class: t.class.clone(),
                                    want: Want::Relation,
                                    formatted: false,
                                    strict: true,
                                });
                            }
                        }
                    }
                    // Query::with('author'), joinWith(['author'])
                    if let Some(t) = rt.as_ref().filter(|t| t.query) {
                        if matches!(name.as_str(), "with" | "joinwith" | "innerjoinwith") {
                            return Some(AttrRef {
                                class: t.class.clone(),
                                want: Want::Relation,
                                formatted: false,
                                strict: true,
                            });
                        }
                        if matches!(
                            name.as_str(),
                            "select" | "addselect" | "groupby" | "indexby" | "orderby" | "addorderby"
                        ) && (n == 0 || !sc.slots[0].is_key)
                            && !sc.lit.prefix.contains(' ')
                        {
                            return attr(t.class.clone(), false);
                        }
                    }
                }
                // ->where(['attr' => 1]), ->orderBy(['attr' => SORT_DESC])
                if call.arg_index == 0 && n == 1 && sc.slots[0].is_key {
                    if let Some(t) = receiver_ty(ctx, call).filter(|t| t.query) {
                        if CONDITION_METHODS.iter().any(|m| m.eq_ignore_ascii_case(&name))
                            || matches!(name.as_str(), "orderby" | "addorderby")
                        {
                            return attr(t.class, true);
                        }
                    }
                }
            }
            if call.kind == CallKind::Static && call.arg_index <= 1 && n == 1 && sc.slots[0].is_key {
                // Post::findOne(['slug' => $s]), Post::updateAll(['a' => 1], ['b' => 2])
                let class = match call.class.as_deref()? {
                    c if matches!(c.to_ascii_lowercase().as_str(), "self" | "static") => class_of_this(ctx, call.node)?,
                    c => c.to_string(),
                };
                if is_active_record(ctx.index, &class)
                    && matches!(name.as_str(), "findone" | "findall" | "updateall" | "deleteall" | "updateallcounters")
                {
                    return attr(class, true);
                }
            }
            // DetailView::widget(['model' => $m, 'attributes' => ['title', ['attribute' => 'x']]])
            if call.kind == CallKind::Static && (name == "widget" || name == "begin") && n >= 2 {
                let class = call.class.clone()?;
                let is_detail = ctx.index.is_a(&class, "yii\\widgets\\DetailView") || class.ends_with("DetailView");
                let is_grid = ctx.index.is_a(&class, "yii\\grid\\GridView") || class.ends_with("GridView");
                if !is_detail && !is_grid {
                    return None;
                }
                let list_key = if is_detail { "attributes" } else { "columns" };
                let (ok, formatted) =
                    if n == 2 && sc.slots[1].key.as_deref() == Some(list_key) && sc.slots[0].key.is_none() {
                        (true, true)
                    } else if n == 3
                        && sc.slots[0].key.as_deref() == Some("attribute")
                        && !sc.slots[0].is_key
                        && sc.slots[2].key.as_deref() == Some(list_key)
                    {
                        (true, false)
                    } else {
                        (false, false)
                    };
                if !ok {
                    return None;
                }
                let outer = sc.outer_array?;
                let model_key = if is_detail { "model" } else { "filterModel" };
                let class = infer::model_class(ctx, array_value(outer, model_key, ctx.src)?)?;
                return Some(AttrRef { class, want: Want::Attribute, formatted, strict: is_detail });
            }
            None
        }
        _ => None,
    }
}

const BUILTIN_VALIDATORS: &[(&str, &str)] = &[
    ("boolean", "yii\\validators\\BooleanValidator"),
    ("captcha", "yii\\captcha\\CaptchaValidator"),
    ("compare", "yii\\validators\\CompareValidator"),
    ("date", "yii\\validators\\DateValidator"),
    ("datetime", "yii\\validators\\DateValidator"),
    ("time", "yii\\validators\\DateValidator"),
    ("default", "yii\\validators\\DefaultValueValidator"),
    ("double", "yii\\validators\\NumberValidator"),
    ("each", "yii\\validators\\EachValidator"),
    ("email", "yii\\validators\\EmailValidator"),
    ("exist", "yii\\validators\\ExistValidator"),
    ("file", "yii\\validators\\FileValidator"),
    ("filter", "yii\\validators\\FilterValidator"),
    ("image", "yii\\validators\\ImageValidator"),
    ("in", "yii\\validators\\RangeValidator"),
    ("integer", "yii\\validators\\NumberValidator"),
    ("match", "yii\\validators\\RegularExpressionValidator"),
    ("number", "yii\\validators\\NumberValidator"),
    ("required", "yii\\validators\\RequiredValidator"),
    ("safe", "yii\\validators\\SafeValidator"),
    ("string", "yii\\validators\\StringValidator"),
    ("trim", "yii\\validators\\FilterValidator"),
    ("unique", "yii\\validators\\UniqueValidator"),
    ("url", "yii\\validators\\UrlValidator"),
    ("ip", "yii\\validators\\IpValidator"),
];

/// The validator class for a name in `rules()` (built-in name or class).
pub fn validator_class(name: &str) -> Option<&'static str> {
    BUILTIN_VALIDATORS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

fn strip_attr(v: &str, formatted: bool) -> &str {
    let v = if formatted { v.split(':').next().unwrap_or(v) } else { v };
    // Tabular / array inputs: `[0]title`, `title[en]`, and `!title` (unsafe).
    let v = v.trim_start_matches('!');
    let v = match v.strip_prefix('[') {
        Some(r) => r.find(']').map(|i| &r[i + 1..]).unwrap_or(v),
        None => v,
    };
    v.split('[').next().unwrap_or(v)
}

fn item_for(a: &Attr, span: Span) -> Item {
    let kind = match a.source {
        AttrSource::Relation => ItemKind::Reference,
        AttrSource::Getter => ItemKind::Method,
        _ => ItemKind::Field,
    };
    let sort = match a.source {
        AttrSource::Column => "0",
        AttrSource::Property => "1",
        AttrSource::DocProperty => "2",
        AttrSource::Relation => "3",
        AttrSource::Getter => "4",
    };
    Item::new(a.name.clone(), kind, span)
        .detail(a.ty.clone().unwrap_or_default())
        .doc(a.doc.clone())
        .sort(format!("{sort}{}", a.name))
}

pub fn complete(ctx: &Ctx, sc: &StringContext, r: &AttrRef) -> Vec<Item> {
    let content_end = if r.formatted {
        let rest = &ctx.src[sc.lit.content_start..sc.lit.content_end];
        sc.lit.content_start + rest.find(':').unwrap_or(rest.len())
    } else {
        sc.lit.content_end
    };
    let span = span_at(ctx.src, sc.lit.content_start, content_end);
    match r.want {
        Want::Validator => {
            let mut items: Vec<Item> = BUILTIN_VALIDATORS
                .iter()
                .map(|(n, c)| Item::new(*n, ItemKind::Keyword, span).detail(format!("\\{c}")).sort(format!("0{n}")))
                .collect();
            for c in ctx.index.hierarchy(&r.class).iter().filter(|c| !c.vendor) {
                for m in &c.methods {
                    if !m.is_static && !m.params.is_empty() && !m.name.starts_with("get") && !m.name.starts_with("__") {
                        items.push(
                            Item::new(m.name.clone(), ItemKind::Method, span)
                                .detail("inline validator")
                                .sort(format!("1{}", m.name)),
                        );
                    }
                }
            }
            items
        }
        Want::Scenario => {
            let mut names = vec!["default".to_string()];
            for c in ctx.index.hierarchy(&r.class).iter().filter(|c| !c.vendor) {
                for (k, _) in &c.consts {
                    if k.starts_with("SCENARIO_") {
                        names.push(k.clone());
                    }
                }
                if let Some(Value::Array(a)) = c.method("scenarios").and_then(|m| m.returns.as_ref()) {
                    names.extend(a.entries.iter().filter_map(|e| e.key.as_str().map(String::from)));
                }
            }
            names.retain(|n| !n.starts_with("SCENARIO_"));
            names.sort();
            names.dedup();
            names.into_iter().map(|n| Item::new(n, ItemKind::Value, span).detail("scenario")).collect()
        }
        Want::Attribute | Want::Relation => {
            let Some(info) = model_info(ctx.root, &r.class) else { return vec![] };
            info.attrs
                .iter()
                .filter(|a| match r.want {
                    Want::Relation => a.source == AttrSource::Relation,
                    _ => !matches!(a.source, AttrSource::Relation | AttrSource::Getter),
                })
                .map(|a| item_for(a, span))
                .collect()
        }
    }
}

fn find_attr(ctx: &Ctx, sc: &StringContext, r: &AttrRef) -> Option<Attr> {
    let v = sc.lit.value.as_deref()?;
    let name = strip_attr(v, r.formatted);
    let name = if r.want == Want::Relation { name.split('.').next().unwrap_or(name) } else { name };
    let info = model_info(ctx.root, &r.class)?;
    info.get(name).cloned()
}

pub fn hover(ctx: &Ctx, sc: &StringContext, r: &AttrRef) -> Option<String> {
    if r.want == Want::Validator {
        let v = sc.lit.value.as_deref()?;
        return validator_class(v).map(|c| format!("**Yii validator** `{v}`: `\\{c}`"));
    }
    let a = find_attr(ctx, sc, r)?;
    let what = match a.source {
        AttrSource::Relation => "relation",
        AttrSource::Getter => "getter",
        _ => "attribute",
    };
    let mut md = format!("**{what}** `{}` of `\\{}`", a.name, r.class);
    if let Some(t) = &a.ty {
        md.push_str(&format!(": `{t}`"));
    }
    if !a.doc.is_empty() {
        md.push_str(&format!("\n\n{}", a.doc));
    }
    if let Some(t) = &a.target {
        if a.source == AttrSource::Column {
            md.push_str(&format!("\n\nFrom migration `{}`", ctx.rel(&t.path)));
        }
    }
    Some(md)
}

pub fn definition(ctx: &Ctx, sc: &StringContext, r: &AttrRef) -> Vec<Target> {
    if r.want == Want::Validator {
        return vec![];
    }
    find_attr(ctx, sc, r).and_then(|a| a.target).into_iter().collect()
}

pub const DIAG_UNKNOWN_ATTRIBUTE: &str = "unknown-attribute";

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_UNKNOWN_ATTRIBUTE, Some(Severity::Warning)) else { return vec![] };
    let mut out = vec![];
    let mut cache: BTreeMap<String, Option<ModelInfo>> = BTreeMap::new();
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(r) = detect(ctx, &sc) else { continue };
        if !r.strict || !matches!(r.want, Want::Attribute | Want::Relation) {
            continue;
        }
        let Some(v) = sc.lit.value.as_deref() else { continue };
        if v.is_empty() || v.contains('$') || v.contains('{') {
            continue;
        }
        let info = cache.entry(r.class.clone()).or_insert_with(|| model_info(ctx.root, &r.class));
        let Some(info) = info else { continue };
        if !info.complete || overrides_magic(ctx.index, &r.class) {
            continue;
        }
        let name = strip_attr(v, r.formatted);
        let name = if r.want == Want::Relation { name.split('.').next().unwrap_or(name) } else { name };
        let found = match r.want {
            Want::Relation => info.relations().any(|a| a.name == name),
            _ => info.get(name).is_some(),
        };
        if !found {
            let what = if r.want == Want::Relation { "relation" } else { "attribute" };
            out.push(Diag {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                code: DIAG_UNKNOWN_ATTRIBUTE,
                message: format!("Unknown {what} '{name}' of {}", r.class),
                severity: sev,
            });
        }
    }
    out
}

/// Every project class in the `extends` chain was found, and the chain ends
/// in a framework class (framework classes add no attributes of their own).
fn chain_known(index: &ClassIndex, class: &str) -> bool {
    let names = index.ancestor_names(class);
    names.iter().all(|a| index.get(a).is_some() || a.to_ascii_lowercase().starts_with("yii\\"))
        && names.last().map(|l| l.to_ascii_lowercase().starts_with("yii\\")).unwrap_or(false)
}

/// Behaviors from `yii\behaviors` set attributes but add none.
fn harmless_behavior(v: &Value) -> bool {
    let class = match v {
        Value::Str(s) => Some(s.as_str()),
        Value::Array(a) => a.get("class").and_then(|e| e.value.as_str()),
        _ => None,
    };
    class.map(|c| c.trim_start_matches('\\').to_ascii_lowercase().starts_with("yii\\behaviors\\")).unwrap_or(false)
}

/// The project redefines `__get` or attaches behaviors that may add
/// properties: we can't know all names.
fn overrides_magic(index: &ClassIndex, class: &str) -> bool {
    index.hierarchy(class).iter().filter(|c| !c.vendor).any(|c| {
        c.method("__get").is_some()
            || c.method("canGetProperty").is_some()
            || c.method("behaviors")
                .map(|b| match &b.returns {
                    Some(Value::Array(a)) => a.partial || !a.entries.iter().all(|e| harmless_behavior(&e.value)),
                    _ => true,
                })
                .unwrap_or(false)
    })
}

// ---------------------------------------------------------------------------
// `$model->` members

/// `$obj->na|`: the object node and the typed prefix (start..offset).
fn member_at<'t>(ctx: &Ctx<'t>, offset: usize, full_word: bool) -> Option<(Node<'t>, usize, usize)> {
    let b = ctx.src.as_bytes();
    let mut start = offset;
    while start > 0 && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
        start -= 1;
    }
    let mut end = offset;
    if full_word {
        while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
            end += 1;
        }
    }
    if start < 2 || &ctx.src[start - 2..start] != "->" {
        return None;
    }
    let arrow = start - 2;
    if arrow == 0 {
        return None;
    }
    let node = ctx.tree.root_node().descendant_for_byte_range(arrow - 1, arrow - 1)?;
    let mut obj = node;
    while let Some(p) = obj.parent() {
        if p.end_byte() > arrow || p.kind() == "program" {
            break;
        }
        obj = p;
    }
    if obj.end_byte() != arrow {
        return None;
    }
    Some((obj, start, end))
}

/// Members to add after `$model->`: columns, relations and getters that the
/// class doesn't declare (declared ones come from the PHP server).
pub fn complete_member(ctx: &Ctx, offset: usize) -> Vec<Item> {
    let Some((obj, start, _)) = member_at(ctx, offset, false) else { return vec![] };
    if syntax::is_yii_app(obj, ctx.src, &ctx.scope) {
        return vec![];
    }
    let Some(class) = infer::model_class(ctx, obj) else { return vec![] };
    let Some(info) = model_info(ctx.root, &class) else { return vec![] };
    let span = span_at(ctx.src, start, offset);
    info.attrs
        .iter()
        .filter(|a| matches!(a.source, AttrSource::Column | AttrSource::Relation | AttrSource::Getter))
        .filter(|a| {
            ctx.index.find_doc_prop(&class, &a.name).is_none() && ctx.index.find_prop(&class, &a.name).is_none()
        })
        .map(|a| item_for(a, span))
        .collect()
}

fn member_attr(ctx: &Ctx, offset: usize) -> Option<(Attr, String, Span)> {
    let (obj, start, end) = member_at(ctx, offset, true)?;
    if start == end || ctx.src[end..].trim_start().starts_with('(') {
        return None;
    }
    let class = infer::model_class(ctx, obj)?;
    let name = &ctx.src[start..end];
    if ctx.index.find_prop(&class, name).is_some() || ctx.index.find_doc_prop(&class, name).is_some() {
        return None;
    }
    let info = model_info(ctx.root, &class)?;
    let a = info.get(name)?.clone();
    if !matches!(a.source, AttrSource::Column | AttrSource::Relation | AttrSource::Getter) {
        return None;
    }
    Some((a, class, span_at(ctx.src, start, end)))
}

pub fn hover_member(ctx: &Ctx, offset: usize) -> Option<(String, Span)> {
    let (a, class, span) = member_attr(ctx, offset)?;
    let mut md = format!(
        "**{}** `{}` of `\\{class}`",
        if a.source == AttrSource::Relation { "relation" } else { "attribute" },
        a.name
    );
    if let Some(t) = &a.ty {
        md.push_str(&format!(": `{t}`"));
    }
    if !a.doc.is_empty() {
        md.push_str(&format!("\n\n{}", a.doc));
    }
    Some((md, span))
}

pub fn definition_member(ctx: &Ctx, offset: usize) -> Vec<Target> {
    member_attr(ctx, offset).and_then(|(a, _, _)| a.target).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribute_expressions() {
        assert_eq!(strip_attr("[0]title", false), "title");
        assert_eq!(strip_attr("title[en]", false), "title");
        assert_eq!(strip_attr("body:ntext:Body", true), "body");
        assert_eq!(strip_attr("!secret", false), "secret");
    }
}
