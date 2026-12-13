//! Files with Cyrillic and other multi-byte text: every feature must work at
//! every cursor position without panicking, and positions must stay right.
//!
//! Each fixture project is copied to a temporary folder with multi-byte text
//! added to its PHP files (comments, string contents, HTML in views), then
//! completion, hover, definition, code actions, links and diagnostics run at
//! every character boundary next to the added text (ASCII-only stretches are
//! covered by the other tests).

use std::fs;
use std::path::{Path, PathBuf};

use yii2_lsp::engine::Ctx;
use yii2_lsp::feat;
use yii2_lsp::php;
use yii2_lsp::project::Workspace;
use yii2_lsp::settings::Settings;
use yii2_lsp::text::{offset_at, pos_at, Encoding};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A fresh, empty folder for one copy of a fixture.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("yii2-lsp-mb-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_tree(from: &Path, to: &Path, edit: &dyn Fn(&str) -> String) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_tree(&src, &dst, edit);
        } else if src.extension().is_some_and(|x| x == "php") {
            fs::write(&dst, edit(&fs::read_to_string(&src).unwrap())).unwrap();
        } else {
            fs::copy(&src, &dst).unwrap();
        }
    }
}

/// Characters of 2, 3 and 4 bytes next to ASCII punctuation, as in `'а'`,
/// `а)`, `а->` and `а::`.
const NOISE: &str = "а)б;в->г::д'е\"ж ё.中😀";

/// A trailing comment on every line (plain text in the HTML parts of views).
fn with_comments(src: &str) -> String {
    src.lines().map(|l| format!("{l} // {NOISE}")).collect::<Vec<_>>().join("\n") + "\n"
}

/// Cyrillic at both ends of every single-quoted string on a line.
fn with_strings(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        let mut inside = false;
        let mut prev = '\0';
        for c in line.chars() {
            if c == '\'' && prev != '\\' {
                if inside {
                    out.push('я');
                }
                out.push(c);
                if !inside {
                    out.push_str("ўа");
                }
                inside = !inside;
            } else {
                out.push(c);
            }
            prev = c;
        }
        out.push('\n');
    }
    out
}

/// Both of the above with Windows line endings.
fn with_crlf(src: &str) -> String {
    with_comments(&with_strings(src)).replace('\n', "\r\n")
}

fn php_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            php_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "php") {
            out.push(p);
        }
    }
}

/// Runs every feature at every character boundary of every PHP file.
fn exercise(root: &Path) -> usize {
    let ws = Workspace::build(&[root.to_path_buf()], &Settings::default());
    let mut files = vec![];
    php_files(root, &mut files);
    let mut runs = 0;
    for path in files {
        let src = fs::read_to_string(&path).unwrap();
        let Some(tree) = php::parse(&src) else { continue };
        let fc = ws.context_for(&path, &src);
        let Some(ctx) = Ctx::new(&ws, &fc, &path, &src, &tree) else { continue };
        runs += 1;
        let _ = feat::diagnostics(&ctx);
        let _ = feat::links(&ctx);
        let chars: Vec<(usize, char)> = src.char_indices().chain([(src.len(), '\n')]).collect();
        let near = |i: usize| {
            chars[i.saturating_sub(1)..(i + 1).min(chars.len())].iter().any(|(_, c)| !c.is_ascii() || *c == '\r')
        };
        let mut line_start = 0;
        for (i, &(off, _)) in chars.iter().enumerate() {
            if !near(i) {
                continue;
            }
            let _ = feat::complete(&ctx, off);
            let _ = feat::hover(&ctx, off);
            let _ = feat::definition(&ctx, off);
        }
        for &(off, ch) in &chars {
            // Code actions are slower (they collect the diagnostics), so
            // once per line: at its first multi-byte character and for the
            // whole line.
            if ch == '\n' {
                let line = &src[line_start..off];
                if let Some(i) = line.find(|c: char| !c.is_ascii()) {
                    let _ = feat::actions(&ctx, line_start + i, line_start + i);
                    let _ = feat::actions(&ctx, line_start, off);
                }
                line_start = off + 1;
            }
        }
    }
    runs
}

fn exercise_fixture(name: &str) {
    for (kind, edit) in
        [("comments", &with_comments as &dyn Fn(&str) -> String), ("strings", &with_strings), ("crlf", &with_crlf)]
    {
        let root = scratch(&format!("{name}-{kind}"));
        copy_tree(&fixtures().join(name), &root, edit);
        let runs = exercise(&root);
        assert!(runs > 0, "{name}: nothing ran");
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn basic_project() {
    exercise_fixture("basic");
}

#[test]
fn advanced_project() {
    exercise_fixture("advanced");
}

#[test]
fn custom_and_dynamic_projects() {
    exercise_fixture("custom");
    exercise_fixture("dynamic");
    exercise_fixture("mixed");
    exercise_fixture("vendored");
}

#[test]
fn views_and_view_context() {
    exercise_fixture("viewctx");
    exercise_fixture("viewpaths");
}

#[test]
fn types_and_moves() {
    exercise_fixture("types");
    exercise_fixture("moves");
}

// ---------------------------------------------------------------------------
// The crash from a real project and plain results on Cyrillic text

fn viewctx() -> PathBuf {
    fixtures().join("viewctx")
}

fn with_src<R>(ws: &Workspace, file: &str, src: &str, f: impl FnOnce(&Ctx) -> R) -> R {
    let path = viewctx().join(file);
    let tree = php::parse(src).unwrap();
    let fc = ws.context_for(&path, src);
    let ctx = Ctx::new(ws, &fc, &path, src, &tree).expect("no Yii 2 context");
    f(&ctx)
}

fn view_file() -> (&'static str, String) {
    let mut files = vec![];
    php_files(&viewctx().join("views"), &mut files);
    let file =
        files.iter().find(|p| fs::read_to_string(p).unwrap().contains("$this->")).expect("a view that uses $this");
    let rel = file.strip_prefix(viewctx()).unwrap().to_string_lossy().replace('\\', "/");
    (Box::leak(rel.into_boxed_str()), fs::read_to_string(file).unwrap())
}

#[test]
fn cyrillic_before_the_cursor_does_not_crash() {
    let ws = Workspace::build(&[viewctx()], &Settings::default());
    let (file, src) = view_file();
    // `а'` right before the cursor: the old check sliced into the `а`.
    let text = format!("{src}\n<?php $title = 'Главная страница'; ?>\n<h1>Привет</h1>\n");
    with_src(&ws, file, &text, |ctx| {
        for (off, _) in text.char_indices() {
            let _ = feat::complete(ctx, off);
            let _ = feat::hover(ctx, off);
            let _ = feat::definition(ctx, off);
        }
    });
}

#[test]
fn this_works_after_cyrillic_text() {
    let ws = Workspace::build(&[viewctx()], &Settings::default());
    let (file, src) = view_file();
    let plain = format!("{src}\n<?php $this-> ?>\n");
    let cyr = format!("{src}\n<p>Заголовок: «Привет»</p>\n<?php /* Комментарий */ $this-> ?>\n");
    let labels = |text: &str| {
        with_src(&ws, file, text, |ctx| {
            let off = text.rfind("$this->").unwrap() + "$this->".len();
            let mut l: Vec<String> = feat::complete(ctx, off).into_iter().map(|i| i.label).collect();
            l.sort();
            l
        })
    };
    let want = labels(&plain);
    assert!(!want.is_empty(), "no completion after $this-> in {file}");
    assert_eq!(labels(&cyr), want);
}

#[test]
fn positions_count_utf16_units() {
    let text = "<?php\n// Привет 😀\n$a = 'ўзбек'; $this->render('index');\n";
    let off = text.find("render").unwrap();
    let p = pos_at(text, off);
    assert_eq!(p.line, 2);
    assert_eq!(p.col16 as usize, "$a = 'ўзбек'; $this->".encode_utf16().count());
    assert_eq!(p.col8 as usize, "$a = 'ўзбек'; $this->".len());
    for enc in [Encoding::Utf8, Encoding::Utf16] {
        assert_eq!(offset_at(text, p.to_lsp(enc), enc), Some(off));
    }
    // A column in the middle of the emoji (2 UTF-16 units) or past the end of
    // the line lands on a character boundary.
    let mid = lsp_types::Position { line: 1, character: 11 };
    let o = offset_at(text, mid, Encoding::Utf16).unwrap();
    assert!(text.is_char_boundary(o));
    let past = lsp_types::Position { line: 1, character: 500 };
    assert_eq!(offset_at(text, past, Encoding::Utf16), Some(text.find("\n$a").unwrap()));
    let o8 = offset_at(text, lsp_types::Position { line: 1, character: 4 }, Encoding::Utf8).unwrap();
    assert!(text.is_char_boundary(o8));
}

#[test]
fn moving_a_view_next_to_cyrillic_text() {
    let root = scratch("moves-rename");
    copy_tree(&fixtures().join("moves"), &root, &|s: &str| {
        s.replace("return $this->render('index')", "/* Главная страница 😀 */ return $this->render('index')")
    });
    let ws = Workspace::build(std::slice::from_ref(&root), &Settings::default());
    let moves = [feat::moves::Move::new(&root.join("views/site/index.php"), &root.join("views/site/home.php"))];
    let read = |p: &Path| fs::read_to_string(p).ok();
    let ctl = root.join("controllers/SiteController.php");
    let src = fs::read_to_string(&ctl).unwrap();
    let edits = feat::moves::workspace_edits(&ws, &moves, &read);
    let (_, list) = edits.iter().find(|(p, _)| p.ends_with("controllers/SiteController.php")).expect("an edit");
    let (span, text) = &list[0];
    let line = src.lines().nth(span.start.line as usize).unwrap();
    assert!(line.contains("Главная"), "{line}");
    // Both column counts point at the same text.
    let by8 = &line[span.start.col8 as usize..span.end.col8 as usize];
    let units: Vec<u16> = line.encode_utf16().collect();
    let by16 = String::from_utf16(&units[span.start.col16 as usize..span.end.col16 as usize]).unwrap();
    assert_eq!(by8, by16);
    assert!(by8.contains("index"), "{by8}");
    assert!(text.contains("home"), "{text}");
    let _ = fs::remove_dir_all(&root);
}
