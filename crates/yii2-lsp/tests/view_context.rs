//! `$this`, `$this->context` and passed variables in view files, and the
//! parameters of render calls (fixture `tests/fixtures/viewctx`).

use std::path::{Path, PathBuf};

use yii2_lsp::engine::{Action, Change, Ctx, Diag};
use yii2_lsp::feat;
use yii2_lsp::php;
use yii2_lsp::project::Workspace;
use yii2_lsp::settings::Settings;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/viewctx")
}

fn workspace() -> Workspace {
    let ws = Workspace::build(&[root()], &Settings::default());
    assert!(ws.errors.is_empty(), "errors: {:?}", ws.errors);
    ws
}

/// Runs `f` with a context for `file` (relative to the fixture root), with
/// `src` in place of the file's text when given.
fn with_src<R>(ws: &Workspace, file: &str, src: Option<&str>, f: impl FnOnce(&Ctx, &str) -> R) -> R {
    let path = root().join(file);
    let src = match src {
        Some(s) => s.to_string(),
        None => std::fs::read_to_string(&path).unwrap(),
    };
    let tree = php::parse(&src).unwrap();
    let fc = ws.context_for(&path, &src);
    let ctx = Ctx::new(ws, &fc, &path, &src, &tree).expect("no Yii 2 context");
    f(&ctx, &src)
}

fn at(src: &str, needle: &str, extra: usize) -> usize {
    src.find(needle).unwrap_or_else(|| panic!("{needle} not in file")) + extra
}

/// Completion labels with the cursor after `needle` in `src`.
fn complete_src(ws: &Workspace, file: &str, src: &str, needle: &str) -> Vec<String> {
    with_src(ws, file, Some(src), |ctx, src| {
        let mut l: Vec<String> =
            feat::complete(ctx, at(src, needle, needle.len())).into_iter().map(|i| i.label).collect();
        l.sort();
        l
    })
}

fn hover(ws: &Workspace, file: &str, needle: &str, extra: usize) -> String {
    with_src(ws, file, None, |ctx, src| feat::hover(ctx, at(src, needle, extra)).map(|h| h.0).unwrap_or_default())
}

fn definition(ws: &Workspace, file: &str, needle: &str, extra: usize) -> Vec<(String, u32)> {
    with_src(ws, file, None, |ctx, src| {
        let mut out: Vec<(String, u32)> = feat::definition(ctx, at(src, needle, extra))
            .into_iter()
            .map(|t| {
                (
                    t.path.strip_prefix(root()).unwrap().to_string_lossy().replace('\\', "/"),
                    t.span.map(|s| s.start.line + 1).unwrap_or(0),
                )
            })
            .collect();
        out.sort();
        out
    })
}

/// (code, line text) of the view-parameter diagnostics of a file.
fn param_diags(ws: &Workspace, file: &str) -> Vec<(String, String, String)> {
    with_src(ws, file, None, |ctx, src| {
        feat::diagnostics(ctx)
            .into_iter()
            .filter(|d: &Diag| d.code.starts_with("view-") && d.code.ends_with("-param"))
            .map(|d| {
                let line = src.lines().nth(d.span.start.line as usize).unwrap_or("").trim().to_string();
                (d.code.to_string(), line, d.message)
            })
            .collect()
    })
}

fn actions(ws: &Workspace, file: &str, needle: &str) -> Vec<Action> {
    with_src(ws, file, None, |ctx, src| {
        let s = at(src, needle, 0);
        feat::actions(ctx, s, s + needle.len())
    })
}

/// Applies the action's edits to the file's text.
fn apply(ws: &Workspace, file: &str, a: &Action) -> String {
    with_src(ws, file, None, |_, src| {
        let mut edits: Vec<(usize, usize, String)> = a
            .changes
            .iter()
            .map(|c| match c {
                Change::Insert { at, text, .. } | Change::Replace { at, text, .. } => {
                    (offset(src, at.start.line, at.start.col8), offset(src, at.end.line, at.end.col8), text.clone())
                }
                Change::Create { .. } => panic!("unexpected file creation"),
            })
            .collect();
        edits.sort_by_key(|e| std::cmp::Reverse(e.0));
        let mut out = src.to_string();
        for (s, e, t) in edits {
            out.replace_range(s..e, &t);
        }
        // Fixtures may be checked out with CRLF line endings.
        out.replace("\r\n", "\n")
    })
}

/// Byte offset of a line and byte column.
fn offset(src: &str, line: u32, col: u32) -> usize {
    let start: usize = src.split_inclusive('\n').take(line as usize).map(str::len).sum();
    start + col as usize
}

#[test]
fn this_is_the_configured_view_class() {
    let ws = workspace();
    let md = hover(&ws, "views/site/index.php", "$this->title", 1);
    assert!(md.contains("\\app\\components\\View"), "{md}");
    assert!(md.contains("config/web.php"), "{md}");

    let src = std::fs::read_to_string(root().join("views/site/index.php")).unwrap();
    let src = src.replace("<h1><?= $this->brand() ?></h1>", "<h1><?= $this-> ?></h1>");
    let l = complete_src(&ws, "views/site/index.php", &src, "<?= $this->");
    for m in ["brand", "siteTitle", "secret", "registerCss", "title", "render", "context", "viewFile", "trigger"] {
        assert!(l.contains(&m.to_string()), "{m} missing: {l:?}");
    }
    assert!(!l.contains(&"hidden".to_string()), "private member offered: {l:?}");

    // `@var yii\web\View $this`: only what the tag's class lacks.
    let src = std::fs::read_to_string(root().join("views/site/_part.php")).unwrap();
    let src = src.replace("echo $this->siteTitle;", "echo $this->;");
    let l = complete_src(&ws, "views/site/_part.php", &src, "echo $this->");
    assert!(l.contains(&"brand".to_string()) && l.contains(&"siteTitle".to_string()), "{l:?}");
    assert!(!l.contains(&"registerCss".to_string()) && !l.contains(&"render".to_string()), "{l:?}");

    let d = definition(&ws, "views/site/index.php", "$this->brand()", "$this->b".len());
    assert_eq!(d, [("components/View.php".to_string(), 10)]);
}

#[test]
fn context_is_the_caller() {
    let ws = workspace();
    // A controller's view.
    let src = std::fs::read_to_string(root().join("views/site/index.php")).unwrap();
    let src = src.replace("$this->context->menu;", "$this->context->;");
    let l = complete_src(&ws, "views/site/index.php", &src, "$this->context->");
    for m in ["menu", "id", "layout", "enableCsrfValidation", "render", "getViewPath"] {
        assert!(l.contains(&m.to_string()), "{m} missing: {l:?}");
    }
    let md = hover(&ws, "views/site/index.php", "context->menu", 1);
    assert!(md.contains("\\app\\controllers\\SiteController") && md.contains("controllers/SiteController.php"), "{md}");
    let d = definition(&ws, "views/site/index.php", "context->menu", 1);
    assert_eq!(d, [("controllers/SiteController.php".to_string(), 8)]);
    let d = definition(&ws, "views/site/index.php", "context->menu", "context->m".len());
    assert_eq!(d, [("controllers/SiteController.php".to_string(), 11)]);

    // A nested view keeps the outer view's context.
    let src = std::fs::read_to_string(root().join("views/site/_part.php")).unwrap();
    let src = src.replace("echo $this->context->menu;", "echo $this->context->;");
    let l = complete_src(&ws, "views/site/_part.php", &src, "$this->context->");
    assert!(l.contains(&"menu".to_string()), "{l:?}");
    let md = hover(&ws, "views/site/_part.php", "context->menu", 1);
    assert!(md.contains("through `views/site/index.php`"), "{md}");

    // Rendered by a controller and by a widget.
    let md = hover(&ws, "views/shared/card.php", "context->size", 1);
    assert!(md.contains("\\app\\controllers\\SiteController | \\app\\widgets\\Card"), "{md}");
    let src = std::fs::read_to_string(root().join("views/shared/card.php")).unwrap();
    let src = src.replace("echo $this->context->size;", "echo $this->context->;");
    let l = complete_src(&ws, "views/shared/card.php", &src, "$this->context->");
    assert!(l.contains(&"menu".to_string()) && l.contains(&"size".to_string()), "{l:?}");

    // A layout nobody renders by name: a controller.
    let src = std::fs::read_to_string(root().join("views/layouts/main.php")).unwrap();
    let src = src.replace("echo $this->context->layout;", "echo $this->context->;");
    let l = complete_src(&ws, "views/layouts/main.php", &src, "$this->context->");
    assert!(l.contains(&"layout".to_string()) && l.contains(&"enableCsrfValidation".to_string()), "{l:?}");
    assert!(!l.contains(&"menu".to_string()), "{l:?}");
}

#[test]
fn views_rendering_each_other() {
    let ws = workspace();
    // a <-> b, and a is rendered by SiteController: no endless loop.
    let src = std::fs::read_to_string(root().join("views/cycle/b.php")).unwrap();
    let src = src.replace("echo $this->render('a');", "echo $this->render('a');\necho $this->context->;");
    let l = complete_src(&ws, "views/cycle/b.php", &src, "$this->context->");
    assert!(l.contains(&"menu".to_string()), "{l:?}");
    let md = hover(&ws, "views/cycle/a.php", "context->id", 1);
    assert!(md.contains("SiteController"), "{md}");
}

#[test]
fn passed_variables() {
    let ws = workspace();
    let md = hover(&ws, "views/site/index.php", "$post->title", 1);
    assert!(md.contains("\\app\\models\\Post"), "{md}");
    assert!(md.contains("controllers/SiteController.php:16"), "{md}");
    assert!(md.contains("Not passed by 1 other caller"), "{md}");

    let src = std::fs::read_to_string(root().join("views/site/index.php")).unwrap();
    let src = src.replace("<p><?= $post->title ?></p>", "<p><?= $post-> ?></p>");
    let l = complete_src(&ws, "views/site/index.php", &src, "$post->");
    assert!(l.contains(&"title".to_string()) && l.contains(&"url".to_string()), "{l:?}");

    // Through a nested view.
    let md = hover(&ws, "views/site/_part.php", "$post->url", 1);
    assert!(md.contains("\\app\\models\\Post") && md.contains("views/site/index.php:9"), "{md}");

    let d = definition(&ws, "views/site/index.php", "$post->title", 1);
    let files: Vec<&str> = d.iter().map(|(f, _)| f.as_str()).collect();
    assert!(files.iter().all(|f| *f == "controllers/SiteController.php"), "{d:?}");
    assert!(d.contains(&("controllers/SiteController.php".to_string(), 16)), "{d:?}");
    assert!(d.contains(&("controllers/SiteController.php".to_string(), 23)), "{d:?}");
}

#[test]
fn parameter_names() {
    let ws = workspace();
    let src = std::fs::read_to_string(root().join("controllers/SiteController.php")).unwrap();
    let src = src.replace("['title' => 'Missing']", "['title' => 'Missing', '']");
    let l = complete_src(&ws, "controllers/SiteController.php", &src, "'Missing', '");
    assert_eq!(l, ["hint", "post"]);
    let md = hover(&ws, "controllers/SiteController.php", "'title' => 'Missing'", 2);
    assert!(md.contains("views/site/index.php") && md.contains("used"), "{md}");
}

#[test]
fn missing_and_unused_parameters() {
    let ws = workspace();
    let d = param_diags(&ws, "controllers/SiteController.php");
    assert_eq!(
        d,
        [
            (
                "view-unused-param".to_string(),
                "return $this->render('index', ['post' => $post, 'title' => 'Home', 'extra' => 1]);".to_string(),
                "views/site/index.php doesn't use $extra".to_string()
            ),
            (
                "view-missing-param".to_string(),
                "return $this->render('index', ['title' => 'Missing']);".to_string(),
                "views/site/index.php uses $post, but this call doesn't pass it".to_string()
            ),
        ]
    );
    assert!(param_diags(&ws, "widgets/Card.php").is_empty());
    assert!(param_diags(&ws, "views/site/index.php").is_empty());

    let a = actions(&ws, "controllers/SiteController.php", "['title' => 'Missing']");
    let fix = a.iter().find(|a| a.fixes == Some("view-missing-param")).expect("no fix");
    let out = apply(&ws, "controllers/SiteController.php", fix);
    assert!(out.contains("['title' => 'Missing', 'post' => $post]"), "{out}");

    let a = actions(&ws, "controllers/SiteController.php", "'extra' => 1");
    let fix = a.iter().find(|a| a.fixes == Some("view-unused-param")).expect("no fix");
    let out = apply(&ws, "controllers/SiteController.php", fix);
    assert!(out.contains("['post' => $post, 'title' => 'Home']);"), "{out}");
}

#[test]
fn var_tags_and_context_variable() {
    let ws = workspace();
    let a = actions(&ws, "views/site/index.php", "$this->title");
    let tags = a.iter().find(|a| a.title.starts_with("Add @var tags")).expect("no tags action");
    let out = apply(&ws, "views/site/index.php", tags);
    assert!(
        out.starts_with(
            "<?php\n/** @var \\app\\components\\View $this */\n/** @var mixed $hint */\n\
             /** @var \\app\\models\\Post $post */\n/** @var mixed $title */\n"
        ),
        "{out}"
    );
    let ctx = a.iter().find(|a| a.title.contains("$context")).expect("no context action");
    let out = apply(&ws, "views/site/index.php", ctx);
    assert!(
        out.contains("/** @var \\app\\controllers\\SiteController $context */\n$context = $this->context;\n"),
        "{out}"
    );

    // The stock class in an existing tag becomes the configured one.
    let a = actions(&ws, "views/site/_part.php", "$this->siteTitle");
    let tags = a.iter().find(|a| a.title.starts_with("Add @var tags")).expect("no tags action");
    let out = apply(&ws, "views/site/_part.php", tags);
    assert!(out.contains("/** @var \\app\\components\\View $this */"), "{out}");
    assert!(!out.contains("yii\\web\\View $this"), "{out}");
    assert!(out.contains("/** @var \\app\\models\\Post $post */"), "{out}");
}
