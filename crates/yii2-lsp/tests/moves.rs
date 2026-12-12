//! Moving view files rewrites the view names that point to them
//! (fixture `tests/fixtures/moves`).

use std::path::{Path, PathBuf};

use yii2_lsp::engine::{Change, Ctx};
use yii2_lsp::feat;
use yii2_lsp::feat::moves::{workspace_edits, Move};
use yii2_lsp::php;
use yii2_lsp::project::Workspace;
use yii2_lsp::settings::Settings;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/moves")
}

fn workspace() -> Workspace {
    let ws = Workspace::build(&[root()], &Settings::default());
    assert!(ws.errors.is_empty(), "errors: {:?}", ws.errors);
    ws
}

/// `(file, line text before, new name)` for moving `from` to `to`.
fn renames(ws: &Workspace, moves: &[(&str, &str)]) -> Vec<(String, String, String)> {
    let moves: Vec<Move> = moves.iter().map(|(a, b)| Move::new(&root().join(a), &root().join(b))).collect();
    let read = |p: &Path| std::fs::read_to_string(p).ok();
    let mut out = vec![];
    for (path, edits) in workspace_edits(ws, &moves, &read) {
        let src = std::fs::read_to_string(&path).unwrap();
        let rel = path.strip_prefix(root()).unwrap().to_string_lossy().replace('\\', "/");
        for (span, text) in edits {
            let line = src.lines().nth(span.start.line as usize).unwrap().trim().to_string();
            out.push((rel.clone(), line, text));
        }
    }
    out.sort();
    out
}

fn r(file: &str, line: &str, name: &str) -> (String, String, String) {
    (file.to_string(), line.to_string(), name.to_string())
}

const CTL: &str = "controllers/SiteController.php";
const INDEX: &str = "views/site/index.php";

#[test]
fn rename_in_the_same_folder() {
    let ws = workspace();
    assert_eq!(
        renames(&ws, &[("views/site/_item.php", "views/site/_row.php")]),
        vec![
            r(CTL, "return $this->renderPartial('_item', ['id' => 1]);", "_row"),
            r(INDEX, "<ul><?= $this->render('_item', ['id' => 2]) ?></ul>", "_row"),
        ]
    );
}

#[test]
fn move_to_another_folder() {
    let ws = workspace();
    // A relative name can't reach another folder: `//` (the app's views).
    assert_eq!(
        renames(&ws, &[("views/site/_item.php", "views/shared/_item.php")]),
        vec![
            r(CTL, "return $this->renderPartial('_item', ['id' => 1]);", "//shared/_item"),
            r(INDEX, "<ul><?= $this->render('_item', ['id' => 2]) ?></ul>", "//shared/_item"),
        ]
    );
}

#[test]
fn the_moved_view_keeps_its_own_references() {
    let ws = workspace();
    // Renamed in place: its relative `_item` still works, nothing to change there.
    assert_eq!(
        renames(&ws, &[("views/site/index.php", "views/site/home.php")]),
        vec![r(CTL, "return $this->render('index');", "home")]
    );
    // Moved away: its relative `_item` now needs the full name.
    assert_eq!(
        renames(&ws, &[("views/site/index.php", "views/other/index.php")]),
        vec![
            r(CTL, "return $this->render('index');", "//other/index"),
            r(INDEX, "<ul><?= $this->render('_item', ['id' => 2]) ?></ul>", "//site/_item"),
        ]
    );
    // Moved together with its partial: nothing changes inside it.
    assert_eq!(
        renames(
            &ws,
            &[("views/site/index.php", "views/other/index.php"), ("views/site/_item.php", "views/other/_item.php")]
        ),
        vec![
            r(CTL, "return $this->render('index');", "//other/index"),
            r(CTL, "return $this->renderPartial('_item', ['id' => 1]);", "//other/_item"),
        ]
    );
}

#[test]
fn folder_moves_and_name_styles() {
    let ws = workspace();
    assert_eq!(
        renames(&ws, &[("views/shared", "views/common")]),
        vec![
            r(CTL, "return $this->renderAjax('//shared/box');", "//common/box"),
            r(INDEX, "<?= $this->render('//shared/box') ?>", "//common/box"),
        ]
    );
    assert_eq!(
        renames(&ws, &[("views/site/about.php", "views/site/about-us.php")]),
        vec![r(CTL, "return $this->render('/site/about');", "/site/about-us")]
    );
    assert_eq!(
        renames(&ws, &[("views/site/contact.php", "views/site/contact-us.php")]),
        vec![r(CTL, "return $this->render('@app/views/site/contact');", "@app/views/site/contact-us")]
    );
    assert_eq!(
        renames(&ws, &[("views/layouts/main.php", "views/layouts/site.php")]),
        vec![r(CTL, "public $layout = 'main';", "site")]
    );
    assert_eq!(
        renames(&ws, &[("mail/welcome.php", "mail/hello.php")]),
        vec![r(CTL, "Yii::$app->mailer->compose('welcome')->send();", "hello")]
    );
}

#[test]
fn unclear_names_are_left_alone() {
    let ws = workspace();
    // `render($flag ? 'a' : 'b')`: a branch, not a plain name.
    assert_eq!(renames(&ws, &[("views/site/a.php", "views/site/c.php")]), vec![]);
    // Not a PHP file or folder.
    assert_eq!(renames(&ws, &[("composer.json", "composer2.json")]), vec![]);
}

#[test]
fn quick_fix_after_a_move_outside_the_editor() {
    let ws = workspace();
    let path = root().join(CTL);
    let src = std::fs::read_to_string(&path).unwrap();
    let tree = php::parse(&src).unwrap();
    let fc = ws.context_for(&path, &src);
    let ctx = Ctx::new(&ws, &fc, &path, &src, &tree).unwrap();
    let at = src.find("'moved-away'").unwrap() + 2;
    let actions: Vec<_> = feat::actions(&ctx, at, at).into_iter().filter(|a| a.title.contains("moved view")).collect();
    assert_eq!(actions.len(), 1, "{:?}", actions.iter().map(|a| &a.title).collect::<Vec<_>>());
    assert_eq!(actions[0].title, "Yii2: use moved view '//archive/moved-away'");
    assert!(matches!(&actions[0].changes[0], Change::Insert { text, .. } if text == "//archive/moved-away"));
    // An existing view gets no such fix.
    let at = src.find("'index'").unwrap() + 2;
    assert!(feat::actions(&ctx, at, at).iter().all(|a| !a.title.contains("moved view")));
}
