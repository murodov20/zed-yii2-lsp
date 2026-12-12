fn main() {
    let src = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let tree = yii2_lsp::php::parse(&src).unwrap();
    let mut c = tree.walk();
    let mut depth = 0;
    loop {
        let n = c.node();
        if n.is_named() {
            let field = c.field_name().map(|f| format!("{f}: ")).unwrap_or_default();
            let t = &src[n.byte_range()];
            let t = if n.child_count() == 0 || t.len() < 40 { t.replace('\n', " ") } else { String::new() };
            println!("{}{}{} {}", "  ".repeat(depth), field, n.kind(), t);
        }
        if c.goto_first_child() {
            depth += 1;
            continue;
        }
        loop {
            if c.goto_next_sibling() {
                break;
            }
            if !c.goto_parent() {
                return;
            }
            depth -= 1;
        }
    }
}
