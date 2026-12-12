//! View names whose view path or name depends on a condition: every
//! candidate is offered (fixture `tests/fixtures/viewpaths`).

use std::path::{Path, PathBuf};

use yii2_lsp::engine::{Change, Ctx, Target};
use yii2_lsp::feat;
use yii2_lsp::php;
use yii2_lsp::project::Workspace;
use yii2_lsp::settings::Settings;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/viewpaths")
}

fn workspace() -> Workspace {
    let ws = Workspace::build(&[root()], &Settings::default());
    assert!(ws.errors.is_empty(), "errors: {:?}", ws.errors);
    ws
}

/// Runs `f` with a context for `file` (relative to the fixture root).
fn with_ctx<R>(ws: &Workspace, file: &str, f: impl FnOnce(&Ctx, &str) -> R) -> R {
    let path = root().join(file);
    let src = std::fs::read_to_string(&path).unwrap();
    let tree = php::parse(&src).unwrap();
    let fc = ws.context_for(&path, &src);
    let ctx = Ctx::new(ws, &fc, &path, &src, &tree).expect("no Yii 2 context");
    f(&ctx, &src)
}

/// Offset of `needle` in `src` plus `extra` bytes.
fn at(src: &str, needle: &str, extra: usize) -> usize {
    src.find(needle).unwrap_or_else(|| panic!("{needle} not in file")) + extra
}

fn rel(targets: &[Target]) -> Vec<String> {
    let mut out: Vec<String> =
        targets.iter().map(|t| t.path.strip_prefix(root()).unwrap().to_string_lossy().replace('\\', "/")).collect();
    out.sort();
    out
}

fn definition(ws: &Workspace, file: &str, needle: &str, extra: usize) -> Vec<String> {
    with_ctx(ws, file, |ctx, src| rel(&feat::definition(ctx, at(src, needle, extra))))
}

fn hover(ws: &Workspace, file: &str, needle: &str, extra: usize) -> String {
    with_ctx(ws, file, |ctx, src| feat::hover(ctx, at(src, needle, extra)).map(|h| h.0).unwrap_or_default())
}

/// Diagnostic messages on the line that contains `needle` (all lines when empty).
fn missing_views(ws: &Workspace, file: &str) -> Vec<(String, String)> {
    with_ctx(ws, file, |ctx, src| {
        feat::diagnostics(ctx)
            .into_iter()
            .filter(|d| d.code == "view-not-found")
            .map(|d| {
                let line = src.lines().nth(d.span.start.line as usize).unwrap_or("").trim().to_string();
                (line, d.message)
            })
            .collect()
    })
}

const SALES: &str = "controllers/SalesController.php";

#[test]
fn conditional_get_view_path_gives_both_folders() {
    let ws = workspace();
    // The user's own `getViewPath()`: `$viewPath . '/redesign'` or `$viewPath`.
    assert_eq!(
        definition(&ws, SALES, "render('index')", "render('".len() + 1),
        ["views/sales/index.php", "views/sales/redesign/index.php"]
    );
    assert_eq!(definition(&ws, SALES, "render('only-new')", 9), ["views/sales/redesign/only-new.php"]);
    assert_eq!(definition(&ws, SALES, "render('only-old')", 9), ["views/sales/only-old.php"]);

    let md = hover(&ws, SALES, "render('index')", 9);
    assert!(md.contains("one of 2"), "{md}");
    assert!(md.contains("views/sales/redesign/index.php"), "{md}");

    // Completion lists the views of both folders.
    let labels: Vec<String> = with_ctx(&ws, SALES, |ctx, src| {
        feat::complete(ctx, at(src, "render('only-new')", "render('".len())).into_iter().map(|i| i.label).collect()
    });
    for l in ["index", "only-new", "only-old", "card-small", "card-big", "redesign/"] {
        assert!(labels.contains(&l.to_string()), "{l} not offered: {labels:?}");
    }
    assert_eq!(labels.iter().filter(|l| *l == "index").count(), 1, "index offered twice: {labels:?}");
}

#[test]
fn missing_view_only_when_no_candidate_exists() {
    let ws = workspace();
    let diags = missing_views(&ws, SALES);
    let lines: Vec<&str> = diags.iter().map(|(l, _)| l.as_str()).collect();
    assert!(lines.contains(&"return $this->render('missing-everywhere');"), "{diags:?}");
    assert!(lines.contains(&"return $this->render('card-' . $kind);"), "{diags:?}");
    assert_eq!(diags.len(), 2, "{diags:?}");
    let msg = &diags.iter().find(|(l, _)| l.contains("missing-everywhere")).unwrap().1;
    assert!(msg.contains("views/sales/missing-everywhere.php"), "{msg}");
    assert!(msg.contains("views/sales/redesign/missing-everywhere.php"), "{msg}");

    // One "create view" quick fix per candidate folder.
    let titles: Vec<String> = with_ctx(&ws, SALES, |ctx, src| {
        let o = at(src, "missing-everywhere", 1);
        feat::actions(ctx, o, o)
            .into_iter()
            .filter(|a| a.changes.iter().any(|c| matches!(c, Change::Create { .. })))
            .map(|a| a.title)
            .collect()
    });
    assert_eq!(
        titles,
        // In the order the code returns the folders.
        ["Create view views/sales/redesign/missing-everywhere.php", "Create view views/sales/missing-everywhere.php"]
    );
}

#[test]
fn conditional_view_names() {
    let ws = workspace();
    // `$mobile ? 'index-mobile' : 'index'`: each branch is a view name.
    assert_eq!(
        definition(&ws, SALES, "'index-mobile' : 'index'", "'index-mobile' : '".len() + 1),
        ["views/sales/index.php", "views/sales/redesign/index.php"]
    );
    assert!(definition(&ws, SALES, "'index-mobile'", 2).is_empty());
    let labels: Vec<String> = with_ctx(&ws, SALES, |ctx, src| {
        feat::complete(ctx, at(src, "'index-mobile'", 1)).into_iter().map(|i| i.label).collect()
    });
    assert!(labels.contains(&"only-new".to_string()), "{labels:?}");

    // `switch`: a variable assigned in two cases, then passed to render().
    assert_eq!(
        definition(&ws, SALES, "render($view", "render($".len()),
        ["views/sales/only-old.php", "views/sales/redesign/only-new.php"]
    );
    // The literals in the cases are view names too.
    assert_eq!(definition(&ws, SALES, "$view = 'only-new'", 10), ["views/sales/redesign/only-new.php"]);
    let md = hover(&ws, SALES, "render($view", 9);
    assert!(md.contains("one of 4"), "{md}");

    // `match` + concatenation: 'card-small' and 'card-big'.
    assert_eq!(
        definition(&ws, SALES, "renderPartial('card-' . $kind)", "renderPartial('card-' . $".len()),
        ["views/sales/card-small.php", "views/sales/redesign/card-big.php"]
    );
    // A run-time value drops only its own candidate.
    assert_eq!(
        definition(&ws, SALES, "$model->viewName ?? 'index'", 1),
        ["views/sales/index.php", "views/sales/redesign/index.php"]
    );
    let md = hover(&ws, SALES, "$model->viewName ?? 'index'", 1);
    assert!(md.contains("only known at run time"), "{md}");
}

#[test]
fn view_path_from_a_base_controller() {
    let ws = workspace();
    // `RedesignController::getViewPath()`: a theme folder (alias, class
    // constant, `$this->id`) or `parent::getViewPath()` with and without `/redesign`.
    assert_eq!(
        definition(&ws, "controllers/ReportController.php", "'summary'", 2),
        ["views/report/redesign/summary.php", "views/themes/dark/report/summary.php"]
    );
    let md = hover(&ws, "controllers/ReportController.php", "'summary'", 2);
    assert!(md.contains("one of 3"), "{md}");
    assert!(missing_views(&ws, "controllers/ReportController.php").is_empty());
}

#[test]
fn view_path_set_with_set_view_path() {
    let ws = workspace();
    assert_eq!(
        definition(&ws, "controllers/LegacyController.php", "'list'", 2),
        ["views/legacy/list.php", "views/themes/dark/legacy/list.php"]
    );
}

#[test]
fn unknown_view_path_is_silent() {
    let ws = workspace();
    assert!(definition(&ws, "controllers/RuntimeController.php", "'nothing-to-see'", 2).is_empty());
    assert!(missing_views(&ws, "controllers/RuntimeController.php").is_empty());
}

#[test]
fn widget_view_path_with_compound_assignment() {
    let ws = workspace();
    assert_eq!(definition(&ws, "widgets/Banner.php", "'banner'", 2), ["widgets/views/redesign/banner.php"]);
    assert!(missing_views(&ws, "widgets/Banner.php").is_empty());
}
