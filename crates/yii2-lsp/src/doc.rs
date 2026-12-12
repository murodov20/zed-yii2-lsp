//! PHPDoc parsing: just the tags Yii code relies on.

use crate::php::NameScope;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Access {
    ReadWrite,
    Read,
    Write,
}

/// `@property Type $name description`
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DocProperty {
    pub name: String,
    pub ty: Option<String>,
    pub access: Access,
    pub description: String,
}

/// `@method ReturnType name(...)`
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DocMethod {
    pub name: String,
    pub ret: Option<String>,
    pub is_static: bool,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct DocBlock {
    pub summary: String,
    pub var: Option<String>,
    /// `@var Type $name` (inline variable annotations)
    pub var_name: Option<String>,
    /// Text after `@var Type [$name]`.
    pub var_description: String,
    pub ret: Option<String>,
    pub properties: Vec<DocProperty>,
    pub methods: Vec<DocMethod>,
    pub deprecated: bool,
}

const BUILTIN_TYPES: &[&str] = &[
    "int",
    "integer",
    "string",
    "bool",
    "boolean",
    "float",
    "double",
    "array",
    "mixed",
    "void",
    "null",
    "self",
    "static",
    "callable",
    "iterable",
    "object",
    "false",
    "true",
    "never",
    "$this",
    "resource",
    "number",
    "scalar",
    "callable-string",
    "class-string",
    "non-empty-string",
    "positive-int",
    "list",
    "array-key",
];

pub fn is_builtin(t: &str) -> bool {
    BUILTIN_TYPES.contains(&t.to_ascii_lowercase().as_str())
}

/// Resolves class names inside a type expression (`?Foo`, `Foo|null`,
/// `Foo[]`). Generic parts (`array<int, Foo>`) are kept as written.
pub fn resolve_type(ty: &str, scope: &NameScope) -> String {
    let ty = ty.trim();
    if ty.contains('<') || ty.contains('{') || ty.contains('(') {
        return ty.to_string();
    }
    let (nullable, body) = match ty.strip_prefix('?') {
        Some(b) => (true, b),
        None => (false, ty),
    };
    let parts: Vec<String> = body
        .split(['|', '&'])
        .map(|p| {
            let p = p.trim();
            let (base, arr) = match p.strip_suffix("[]") {
                Some(b) => (b, "[]"),
                None => (p, ""),
            };
            if base.is_empty() || is_builtin(base) {
                format!("{base}{arr}")
            } else {
                format!("{}{arr}", scope.resolve_class(base))
            }
        })
        .collect();
    let joined = parts.join("|");
    if nullable {
        format!("{joined}|null")
    } else {
        joined
    }
}

/// Class names in a resolved type (`Foo|null` -> `[Foo]`, `Foo[]` -> `[]`).
pub fn classes_in_type(ty: &str) -> Vec<String> {
    ty.split(['|', '&'])
        .map(|p| p.trim().trim_start_matches('?').trim_start_matches('\\'))
        .filter(|p| !p.is_empty() && !p.ends_with("[]") && !is_builtin(p) && !p.contains('<'))
        .map(String::from)
        .collect()
}

/// Element class of an array type (`Foo[]` -> `Foo`).
pub fn element_class(ty: &str) -> Option<String> {
    ty.split('|').find_map(|p| p.trim().strip_suffix("[]").map(|c| c.trim_start_matches('\\').to_string()))
}

pub fn parse(comment: &str, scope: &NameScope) -> DocBlock {
    let mut doc = DocBlock::default();
    let body = comment.trim().trim_start_matches("/**").trim_end_matches("*/");
    let mut summary_done = false;
    for line in body.lines() {
        let line = line.trim().trim_start_matches('*').trim();
        if line.is_empty() {
            if !doc.summary.is_empty() {
                summary_done = true;
            }
            continue;
        }
        if let Some(tag) = line.strip_prefix('@') {
            summary_done = true;
            let (name, rest) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
            let rest = rest.trim();
            match name {
                "var" => {
                    let mut it = rest.split_whitespace();
                    let a = it.next();
                    let b = it.next();
                    match (a, b) {
                        (Some(v), Some(t)) if v.starts_with('$') => {
                            doc.var = Some(resolve_type(t, scope));
                            doc.var_name = Some(v.trim_start_matches('$').to_string());
                        }
                        (Some(t), b) => {
                            doc.var = Some(resolve_type(t, scope));
                            doc.var_name = b.filter(|v| v.starts_with('$')).map(|v| v.trim_start_matches('$').into());
                        }
                        _ => {}
                    }
                    let skip = 1 + usize::from(doc.var_name.is_some());
                    doc.var_description = rest.split_whitespace().skip(skip).collect::<Vec<_>>().join(" ");
                }
                "return" => doc.ret = rest.split_whitespace().next().map(|t| resolve_type(t, scope)),
                "property" | "property-read" | "property-write" => {
                    let access = match name {
                        "property-read" => Access::Read,
                        "property-write" => Access::Write,
                        _ => Access::ReadWrite,
                    };
                    let mut words = rest.splitn(3, char::is_whitespace);
                    let first = words.next().unwrap_or("");
                    let (ty, pname, desc) = if first.starts_with('$') {
                        (None, first, words.collect::<Vec<_>>().join(" "))
                    } else {
                        let p = words.next().unwrap_or("");
                        (Some(resolve_type(first, scope)), p, words.next().unwrap_or("").to_string())
                    };
                    if let Some(n) = pname.strip_prefix('$') {
                        doc.properties.push(DocProperty {
                            name: n.to_string(),
                            ty,
                            access,
                            description: desc.trim().to_string(),
                        });
                    }
                }
                "method" => {
                    let (is_static, rest) = match rest.strip_prefix("static ") {
                        Some(r) => (true, r.trim()),
                        None => (false, rest),
                    };
                    let head = rest.split('(').next().unwrap_or("").trim();
                    let mut parts: Vec<&str> = head.split_whitespace().collect();
                    if let Some(name) = parts.pop() {
                        let ret = parts.pop().map(|t| resolve_type(t, scope));
                        doc.methods.push(DocMethod { name: name.to_string(), ret, is_static });
                    }
                }
                "deprecated" => doc.deprecated = true,
                _ => {}
            }
        } else if !summary_done {
            if !doc.summary.is_empty() {
                doc.summary.push(' ');
            }
            doc.summary.push_str(line);
        }
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tags() {
        let mut scope = NameScope { namespace: "app\\models".into(), ..Default::default() };
        scope.uses.insert("activequery".into(), "yii\\db\\ActiveQuery".into());
        let d = parse(
            "/**\n * Post model.\n *\n * @property int $id\n * @property-read User|null $author the author\n * @property $loose\n * @method static ActiveQuery find()\n * @return ActiveQuery\n */",
            &scope,
        );
        assert_eq!(d.summary, "Post model.");
        assert_eq!(d.properties.len(), 3);
        assert_eq!(d.properties[1].ty.as_deref(), Some("app\\models\\User|null"));
        assert_eq!(d.properties[1].access, Access::Read);
        assert_eq!(d.properties[2].ty, None);
        assert_eq!(d.methods[0].ret.as_deref(), Some("yii\\db\\ActiveQuery"));
        assert!(d.methods[0].is_static);
        assert_eq!(d.ret.as_deref(), Some("yii\\db\\ActiveQuery"));
        let v = parse("/** @var $model \\app\\models\\Post */", &scope);
        assert_eq!(v.var.as_deref(), Some("app\\models\\Post"));
        assert_eq!(v.var_name.as_deref(), Some("model"));
        let v = parse("/** @var Post[] $posts */", &scope);
        assert_eq!(v.var.as_deref(), Some("app\\models\\Post[]"));
        assert_eq!(element_class(v.var.as_deref().unwrap()).as_deref(), Some("app\\models\\Post"));
        assert_eq!(resolve_type("?string", &scope), "string|null");
    }
}
