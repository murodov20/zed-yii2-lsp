//! Thin helpers over tree-sitter-php.

use std::collections::HashMap;
use tree_sitter::{Node, Parser, Tree};

pub fn parse(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_php::LANGUAGE_PHP.into()).ok()?;
    parser.parse(source, None)
}

pub fn text<'a>(node: Node, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

/// Named children of a node, skipping comments.
pub fn named_children<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).filter(|n| n.kind() != "comment").collect()
}

/// Decodes a PHP string literal node (`string` or `encapsed_string`).
/// Returns `None` if the string contains interpolation or is a heredoc.
pub fn string_value(node: Node, src: &str) -> Option<String> {
    match node.kind() {
        "string" => {
            let raw = text(node, src);
            let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.peek() {
                        Some('\\') | Some('\'') => out.push(chars.next().unwrap()),
                        _ => out.push('\\'),
                    }
                } else {
                    out.push(c);
                }
            }
            Some(out)
        }
        "encapsed_string" => {
            let mut out = String::new();
            for child in named_children(node) {
                match child.kind() {
                    "string_content" | "string_value" => out.push_str(text(child, src)),
                    "escape_sequence" => out.push_str(&decode_escape(text(child, src))),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn decode_escape(esc: &str) -> String {
    match esc {
        "\\n" => "\n".into(),
        "\\t" => "\t".into(),
        "\\r" => "\r".into(),
        "\\v" => "\x0b".into(),
        "\\e" => "\x1b".into(),
        "\\f" => "\x0c".into(),
        "\\\\" => "\\".into(),
        "\\$" => "$".into(),
        "\\\"" => "\"".into(),
        "\\0" => "\0".into(),
        other => other.to_string(),
    }
}

/// Namespace and `use` imports of a PHP file, for resolving class names.
#[derive(Clone, Debug, Default)]
pub struct NameScope {
    pub namespace: String,
    /// lowercase alias -> fully qualified name (without leading `\`)
    pub uses: HashMap<String, String>,
}

impl NameScope {
    /// Reads `namespace` and `use` declarations from the top level of a file
    /// (and from inside braced namespace blocks).
    pub fn from_tree(root: Node, src: &str) -> NameScope {
        let mut scope = NameScope::default();
        collect_scope(root, src, &mut scope);
        scope
    }

    /// Resolves a class name as written in source (`Foo`, `Foo\Bar`, `\Foo`).
    pub fn resolve_class(&self, written: &str) -> String {
        let written: String = written.chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(abs) = written.strip_prefix('\\') {
            return abs.to_string();
        }
        if let Some(rest) = written.strip_prefix("namespace\\") {
            return join_ns(&self.namespace, rest);
        }
        let (first, rest) = match written.split_once('\\') {
            Some((f, r)) => (f, Some(r)),
            None => (written.as_str(), None),
        };
        if let Some(fq) = self.uses.get(&first.to_ascii_lowercase()) {
            return match rest {
                Some(r) => format!("{fq}\\{r}"),
                None => fq.clone(),
            };
        }
        join_ns(&self.namespace, &written)
    }

    /// True if `Yii` written as-is in this file refers to the global `\Yii` class.
    pub fn yii_is_global(&self) -> bool {
        self.resolve_class("Yii") == "Yii"
    }
}

fn join_ns(ns: &str, name: &str) -> String {
    if ns.is_empty() {
        name.to_string()
    } else {
        format!("{ns}\\{name}")
    }
}

fn collect_scope(node: Node, src: &str, scope: &mut NameScope) {
    for child in named_children(node) {
        match child.kind() {
            "namespace_definition" => {
                if let Some(name) = child.child_by_field_name("name") {
                    scope.namespace = text(name, src).trim_start_matches('\\').to_string();
                }
                if let Some(body) = child.child_by_field_name("body") {
                    collect_scope(body, src, scope);
                }
            }
            "namespace_use_declaration" => collect_use(child, src, scope, ""),
            _ => {}
        }
    }
}

fn collect_use(decl: Node, src: &str, scope: &mut NameScope, prefix: &str) {
    // `use function`/`use const` imports are not class imports.
    let decl_text = text(decl, src);
    let head = decl_text.trim_start_matches("use").trim_start();
    if decl.kind() == "namespace_use_declaration" && (head.starts_with("function ") || head.starts_with("const ")) {
        return;
    }
    let mut group_prefix = prefix.to_string();
    for child in named_children(decl) {
        match child.kind() {
            "namespace_name" | "namespace_name_as_prefix" => {
                group_prefix = text(child, src).trim_matches('\\').to_string();
            }
            "namespace_use_clause" => {
                let parts = named_children(child);
                let Some(name_node) = parts.first() else { continue };
                let raw = text(*name_node, src).trim_start_matches('\\');
                let fq = if group_prefix.is_empty() { raw.to_string() } else { format!("{group_prefix}\\{raw}") };
                let alias = if parts.len() > 1 {
                    text(*parts.last().unwrap(), src).to_string()
                } else {
                    fq.rsplit('\\').next().unwrap_or(&fq).to_string()
                };
                scope.uses.insert(alias.to_ascii_lowercase(), fq);
            }
            "namespace_use_group" => collect_use(child, src, scope, &group_prefix.clone()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(src: &str) -> NameScope {
        let tree = parse(src).unwrap();
        NameScope::from_tree(tree.root_node(), src)
    }

    #[test]
    fn resolves_names() {
        let s = scope("<?php\nnamespace app\\models;\nuse yii\\helpers\\ArrayHelper;\nuse yii\\db\\{Query, Connection as Conn};\nuse Yii;\n");
        assert_eq!(s.resolve_class("ArrayHelper"), "yii\\helpers\\ArrayHelper");
        assert_eq!(s.resolve_class("Conn"), "yii\\db\\Connection");
        assert_eq!(s.resolve_class("Query"), "yii\\db\\Query");
        assert_eq!(s.resolve_class("Post"), "app\\models\\Post");
        assert_eq!(s.resolve_class("\\Foo\\Bar"), "Foo\\Bar");
        assert!(s.yii_is_global());
        let s2 = scope("<?php\nnamespace app\\models;\n");
        assert!(!s2.yii_is_global());
        let s3 = scope("<?php\n$a = 1;\n");
        assert!(s3.yii_is_global());
    }

    #[test]
    fn decodes_strings() {
        let src = "<?php\n$a = ['yii\\\\web\\\\User', \"a\\tb\", \"x$y\"];";
        let tree = parse(src).unwrap();
        let mut found = vec![];
        fn walk(n: Node, src: &str, out: &mut Vec<Option<String>>) {
            if n.kind() == "string" || n.kind() == "encapsed_string" {
                out.push(string_value(n, src));
                return;
            }
            for c in named_children(n) {
                walk(c, src, out);
            }
        }
        walk(tree.root_node(), src, &mut found);
        assert_eq!(found[0].as_deref(), Some("yii\\web\\User"));
        assert_eq!(found[1].as_deref(), Some("a\tb"));
        assert_eq!(found[2], None);
    }
}
