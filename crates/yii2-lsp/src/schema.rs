//! Database tables as the project's migrations describe them. We read
//! `createTable()`, `addColumn()`, ... calls in `up()` / `safeUp()` and replay
//! them in migration order. No database connection is made.

use crate::php;
use crate::text::{span_at, Span};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tree_sitter::Node;

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Column {
    pub name: String,
    /// PHP type of the attribute value (`int`, `string`, ...).
    pub php_type: String,
    /// Column type as written (`string(255)`, `integer`, ...).
    pub db_type: String,
    pub nullable: bool,
    pub primary: bool,
    pub comment: Option<String>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub enum SchemaOp {
    CreateTable { table: String, columns: Vec<Column> },
    AddColumn { table: String, column: Column },
    AlterColumn { table: String, column: Column },
    DropColumn { table: String, name: String },
    RenameColumn { table: String, from: String, to: String },
    DropTable { table: String },
    RenameTable { from: String, to: String },
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    /// Migration file and class that created the table.
    pub file: Option<PathBuf>,
    pub span: Option<Span>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }
}

/// `{{%post}}`, `%post`, `{{post}}`, `"post"`, `schema.post` -> `post`.
pub fn normalize_table(raw: &str, prefix: &str) -> String {
    let mut t = raw.trim().trim_matches(|c| c == '`' || c == '"' || c == '[' || c == ']').to_string();
    if let Some(inner) = t.strip_prefix("{{").and_then(|x| x.strip_suffix("}}")) {
        t = inner.to_string();
    }
    let t = t.trim_start_matches('%');
    let t = if !prefix.is_empty() { t.strip_prefix(prefix).unwrap_or(t) } else { t };
    t.rsplit('.').next().unwrap_or(t).to_ascii_lowercase()
}

/// `Inflector::camel2id($name, '_')`: `PostComment` -> `post_comment`.
pub fn camel2id(name: &str, sep: char) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push(sep);
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

const TYPE_METHODS: &[(&str, &str)] = &[
    ("primaryKey", "int"),
    ("bigPrimaryKey", "int"),
    ("upk", "int"),
    ("ubigpk", "int"),
    ("string", "string"),
    ("char", "string"),
    ("text", "string"),
    ("tinyInteger", "int"),
    ("smallInteger", "int"),
    ("integer", "int"),
    ("bigInteger", "int"),
    ("float", "float"),
    ("double", "float"),
    ("decimal", "string"),
    ("money", "string"),
    ("dateTime", "string"),
    ("timestamp", "string"),
    ("time", "string"),
    ("date", "string"),
    ("binary", "string"),
    ("boolean", "bool"),
    ("json", "array"),
    ("uuid", "string"),
];

const STRING_TYPES: &[(&str, &str)] = &[
    ("pk", "int"),
    ("upk", "int"),
    ("bigpk", "int"),
    ("ubigpk", "int"),
    ("char", "string"),
    ("string", "string"),
    ("varchar", "string"),
    ("text", "string"),
    ("tinyint", "int"),
    ("smallint", "int"),
    ("integer", "int"),
    ("int", "int"),
    ("bigint", "int"),
    ("float", "float"),
    ("double", "float"),
    ("decimal", "string"),
    ("money", "string"),
    ("datetime", "string"),
    ("timestamp", "string"),
    ("time", "string"),
    ("date", "string"),
    ("binary", "string"),
    ("boolean", "bool"),
    ("bool", "bool"),
    ("json", "array"),
    ("jsonb", "array"),
];

/// Reads a column definition expression: `$this->string(64)->notNull()`,
/// `'pk'`, `Schema::TYPE_STRING . ' NOT NULL'`.
fn column_from(name: &str, value: Node, src: &str, key_span: Span) -> Column {
    let mut col = Column {
        name: name.to_string(),
        php_type: "mixed".into(),
        db_type: String::new(),
        nullable: true,
        primary: false,
        comment: None,
        span: key_span,
    };
    // Unwind the method chain.
    let mut node = value;
    loop {
        match node.kind() {
            "member_call_expression" => {
                let Some(n) = node.child_by_field_name("name") else { break };
                let m = php::text(n, src);
                let obj = node.child_by_field_name("object");
                match m {
                    "notNull" => col.nullable = false,
                    "null" => col.nullable = true,
                    "comment" => {
                        col.comment = node
                            .child_by_field_name("arguments")
                            .and_then(|a| php::named_children(a).into_iter().next())
                            .and_then(|a| php::named_children(a).into_iter().last())
                            .and_then(|v| php::string_value(v, src));
                    }
                    _ => {
                        if let Some((_, t)) = TYPE_METHODS.iter().find(|(k, _)| *k == m) {
                            col.php_type = t.to_string();
                            col.db_type = m.to_string();
                            if m.ends_with("rimaryKey") || m.ends_with("pk") {
                                col.primary = true;
                                col.nullable = false;
                            }
                        }
                    }
                }
                match obj {
                    Some(o) => node = o,
                    None => break,
                }
            }
            "string" | "encapsed_string" | "binary_expression" | "class_constant_access_expression" => {
                let text = match node.kind() {
                    "string" | "encapsed_string" => php::string_value(node, src).unwrap_or_default(),
                    _ => php::text(node, src).to_string(),
                };
                let lower = text.to_ascii_lowercase();
                // `Schema::TYPE_STRING . ' NOT NULL'` -> look at the constant name.
                let word = lower
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
                    .find(|w| !w.is_empty())
                    .unwrap_or("")
                    .rsplit("type_")
                    .next()
                    .unwrap_or("")
                    .to_string();
                let word = word.rsplit("::").next().unwrap_or(&word).to_string();
                if let Some((_, t)) = STRING_TYPES.iter().find(|(k, _)| *k == word) {
                    col.php_type = t.to_string();
                    col.db_type = word.clone();
                }
                if word.ends_with("pk") || lower.contains("primary key") {
                    col.primary = true;
                    col.nullable = false;
                }
                if lower.contains("not null") {
                    col.nullable = false;
                }
                break;
            }
            _ => break,
        }
    }
    col
}

fn first_args(call: Node) -> Vec<Node> {
    call.child_by_field_name("arguments")
        .map(|a| {
            php::named_children(a)
                .into_iter()
                .filter(|x| x.kind() == "argument")
                .filter_map(|x| php::named_children(x).into_iter().last())
                .collect()
        })
        .unwrap_or_default()
}

/// Schema operations in a migration's `up()` / `safeUp()` body.
pub fn ops_in(body: Node, src: &str) -> Vec<SchemaOp> {
    let mut out = vec![];
    let mut calls = vec![];
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        if n.kind() == "member_call_expression" {
            calls.push(n);
        }
        if matches!(n.kind(), "anonymous_function" | "arrow_function") {
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    calls.sort_by_key(|n| n.start_byte());
    for call in calls {
        let Some(obj) = call.child_by_field_name("object") else { continue };
        if php::text(obj, src) != "$this" {
            continue;
        }
        let Some(name) = call.child_by_field_name("name") else { continue };
        let args = first_args(call);
        let s = |i: usize| args.get(i).and_then(|a| php::string_value(*a, src));
        let op = match php::text(name, src) {
            "createTable" => {
                let (Some(table), Some(cols)) = (s(0), args.get(1)) else { continue };
                let mut columns = vec![];
                if cols.kind() == "array_creation_expression" {
                    for el in php::named_children(*cols) {
                        if el.kind() != "array_element_initializer" {
                            continue;
                        }
                        let kids = php::named_children(el);
                        if kids.len() < 2 {
                            continue;
                        }
                        let Some(key) = php::string_value(kids[0], src) else { continue };
                        let span = span_at(src, kids[0].start_byte(), kids[0].end_byte());
                        columns.push(column_from(&key, kids[1], src, span));
                    }
                }
                SchemaOp::CreateTable { table, columns }
            }
            m @ ("addColumn" | "alterColumn") => {
                let (Some(table), Some(col), Some(ty)) = (s(0), s(1), args.get(2)) else { continue };
                let a = args[1];
                let column = column_from(&col, *ty, src, span_at(src, a.start_byte(), a.end_byte()));
                if m == "addColumn" {
                    SchemaOp::AddColumn { table, column }
                } else {
                    SchemaOp::AlterColumn { table, column }
                }
            }
            "dropColumn" => {
                let (Some(table), Some(name)) = (s(0), s(1)) else { continue };
                SchemaOp::DropColumn { table, name }
            }
            "renameColumn" => {
                let (Some(table), Some(from), Some(to)) = (s(0), s(1), s(2)) else { continue };
                SchemaOp::RenameColumn { table, from, to }
            }
            "dropTable" => {
                let Some(table) = s(0) else { continue };
                SchemaOp::DropTable { table }
            }
            "renameTable" => {
                let (Some(from), Some(to)) = (s(0), s(1)) else { continue };
                SchemaOp::RenameTable { from, to }
            }
            _ => continue,
        };
        out.push(op);
    }
    out
}

/// Replays migrations (each: file, ops), already in order, into tables.
pub fn replay<'a>(
    migrations: impl Iterator<Item = (&'a PathBuf, &'a [SchemaOp])>,
    prefix: &str,
) -> BTreeMap<String, Table> {
    let mut tables: BTreeMap<String, Table> = BTreeMap::new();
    for (file, ops) in migrations {
        for op in ops {
            match op {
                SchemaOp::CreateTable { table, columns } => {
                    let name = normalize_table(table, prefix);
                    let span = columns.first().map(|c| c.span);
                    tables
                        .insert(name.clone(), Table { name, columns: columns.clone(), file: Some(file.clone()), span });
                }
                SchemaOp::AddColumn { table, column } | SchemaOp::AlterColumn { table, column } => {
                    let t = tables
                        .entry(normalize_table(table, prefix))
                        .or_insert_with(|| Table { name: normalize_table(table, prefix), ..Default::default() });
                    t.columns.retain(|c| c.name != column.name);
                    if t.file.is_none() {
                        t.file = Some(file.clone());
                    }
                    t.columns.push(column.clone());
                }
                SchemaOp::DropColumn { table, name } => {
                    if let Some(t) = tables.get_mut(&normalize_table(table, prefix)) {
                        t.columns.retain(|c| &c.name != name);
                    }
                }
                SchemaOp::RenameColumn { table, from, to } => {
                    if let Some(t) = tables.get_mut(&normalize_table(table, prefix)) {
                        for c in &mut t.columns {
                            if &c.name == from {
                                c.name = to.clone();
                            }
                        }
                    }
                }
                SchemaOp::DropTable { table } => {
                    tables.remove(&normalize_table(table, prefix));
                }
                SchemaOp::RenameTable { from, to } => {
                    if let Some(mut t) = tables.remove(&normalize_table(from, prefix)) {
                        t.name = normalize_table(to, prefix);
                        tables.insert(t.name.clone(), t);
                    }
                }
            }
        }
    }
    tables
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_replays_migrations() {
        let src = r#"<?php
class m200101_000000_post extends \yii\db\Migration {
    public function safeUp() {
        $this->createTable('{{%post}}', [
            'id' => $this->primaryKey(),
            'title' => $this->string(255)->notNull()->comment('Title'),
            'body' => 'text',
            'views' => Schema::TYPE_INTEGER . ' NOT NULL DEFAULT 0',
            'published' => $this->boolean(),
        ]);
        $this->addColumn('{{%post}}', 'old', $this->integer());
        $this->renameColumn('{{%post}}', 'old', 'author_id');
        $this->addColumn('post', 'tmp', $this->string());
        $this->dropColumn('{{%post}}', 'tmp');
    }
}
"#;
        let tree = php::parse(src).unwrap();
        let ops = ops_in(tree.root_node(), src);
        assert_eq!(ops.len(), 5);
        let file = PathBuf::from("/m.php");
        let tables = replay([(&file, ops.as_slice())].into_iter(), "");
        let post = &tables["post"];
        let names: Vec<&str> = post.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["id", "title", "body", "views", "published", "author_id"]);
        let title = post.column("title").unwrap();
        assert_eq!(
            (title.php_type.as_str(), title.nullable, title.comment.as_deref()),
            ("string", false, Some("Title"))
        );
        assert!(post.column("id").unwrap().primary);
        assert_eq!(post.column("views").unwrap().php_type, "int");
        assert!(!post.column("views").unwrap().nullable);
        assert_eq!(post.column("published").unwrap().php_type, "bool");
        assert_eq!(normalize_table("{{%tbl_user}}", "tbl_"), "user");
        assert_eq!(camel2id("PostComment", '_'), "post_comment");
    }
}
