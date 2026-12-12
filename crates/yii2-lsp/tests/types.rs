//! Types of `Yii::createObject()` and of active query chains
//! (fixture `tests/fixtures/types`).

use std::path::{Path, PathBuf};

use yii2_lsp::engine::{Change, Ctx};
use yii2_lsp::feat;
use yii2_lsp::php;
use yii2_lsp::project::Workspace;
use yii2_lsp::settings::Settings;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/types")
}

fn workspace() -> Workspace {
    let ws = Workspace::build(&[root()], &Settings::default());
    assert!(ws.errors.is_empty(), "errors: {:?}", ws.errors);
    ws
}

fn with_ctx<R>(ws: &Workspace, file: &str, f: impl FnOnce(&Ctx, &str) -> R) -> R {
    let path = root().join(file);
    let src = std::fs::read_to_string(&path).unwrap();
    let tree = php::parse(&src).unwrap();
    let fc = ws.context_for(&path, &src);
    let ctx = Ctx::new(ws, &fc, &path, &src, &tree).expect("no Yii 2 context");
    f(&ctx, &src)
}

fn at(src: &str, needle: &str, extra: usize) -> usize {
    src.find(needle).unwrap_or_else(|| panic!("{needle} not in file")) + extra
}

const CTL: &str = "controllers/PostController.php";

fn hover(ws: &Workspace, needle: &str, extra: usize) -> String {
    with_ctx(ws, CTL, |ctx, src| feat::hover(ctx, at(src, needle, extra)).map(|h| h.0).unwrap_or_default())
}

/// The type the hover names, e.g. `\app\models\Post|null`.
fn hover_type(ws: &Workspace, needle: &str, extra: usize) -> String {
    let md = hover(ws, needle, extra);
    md.split("returns `").nth(1).and_then(|r| r.split('`').next()).unwrap_or_default().to_string()
}

#[test]
fn active_query_chains() {
    let ws = workspace();
    // A custom query class and its own scopes keep the query.
    assert_eq!(
        hover_type(&ws, "Post::find()->where", "Post::fi".len()),
        "\\app\\models\\PostQuery<\\app\\models\\Post>"
    );
    assert_eq!(
        hover_type(&ws, "->published()->recent()->one()", "->publ".len()),
        "\\app\\models\\PostQuery<\\app\\models\\Post>"
    );
    assert_eq!(hover_type(&ws, "->recent()->one()", "->rec".len()), "\\app\\models\\PostQuery<\\app\\models\\Post>");
    assert_eq!(hover_type(&ws, "->recent()->one()", "->recent()->o".len()), "\\app\\models\\Post|null");
    assert_eq!(hover_type(&ws, "->published()->all()", "->published()->a".len()), "\\app\\models\\Post[]");
    assert_eq!(hover_type(&ws, "Post::findOne($id)", "Post::findO".len()), "\\app\\models\\Post|null");
    assert_eq!(hover_type(&ws, "Post::findAll(", "Post::findA".len()), "\\app\\models\\Post[]");
    // Relations, through a variable.
    assert_eq!(
        hover_type(&ws, "$found->getComments()", "$found->getC".len()),
        "\\yii\\db\\ActiveQuery<\\app\\models\\Comment>"
    );
    assert_eq!(
        hover_type(&ws, "$found->getComments()->all()", "$found->getComments()->a".len()),
        "\\app\\models\\Comment[]"
    );
    assert_eq!(
        hover_type(&ws, "$found->getAuthor()->one()", "$found->getAuthor()->o".len()),
        "\\app\\models\\Author|null"
    );
    // A plain ActiveQuery, `with()` keeps it.
    assert_eq!(
        hover_type(&ws, "Comment::find()->with('post')->one()", "Comment::find()->with('post')->o".len()),
        "\\app\\models\\Comment|null"
    );
    // A foreach over `all()` gives single models.
    assert_eq!(
        hover_type(&ws, "$p->getComments()->one()", "$p->getComments()->o".len()),
        "\\app\\models\\Comment|null"
    );
    // `asArray()` returns arrays: no model type.
    assert_eq!(hover(&ws, "->asArray()->all()", "->asArray()->a".len()), "");
    // A scope that returns something else (`int`): not ours.
    assert_eq!(hover(&ws, "->countAll()", "->cou".len()), "");
}

#[test]
fn created_objects() {
    let ws = workspace();
    let mailer = "\\app\\components\\Mailer";
    assert_eq!(hover_type(&ws, "Yii::createObject(Mailer::class)", "Yii::create".len()), mailer);
    assert_eq!(hover_type(&ws, "Yii::createObject('app", "Yii::create".len()), mailer);
    assert_eq!(hover_type(&ws, "Yii::createObject(['class'", "Yii::create".len()), mailer);
    assert_eq!(hover_type(&ws, "$container->get(", "$container->g".len()), mailer);
}

#[test]
fn quiet_elsewhere() {
    let ws = workspace();
    // `$this->render()` and ordinary variables are left to the PHP server.
    assert_eq!(hover(&ws, "$this->render('view'", "$this->ren".len()), "");
    assert_eq!(hover(&ws, "$post = Post", 2), "");
}

fn action_titles(ws: &Workspace, file: &str, needle: &str) -> Vec<(String, Vec<Change>)> {
    with_ctx(ws, file, |ctx, src| {
        let o = at(src, needle, 0);
        feat::actions(ctx, o, o).into_iter().map(|a| (a.title, a.changes)).collect()
    })
}

fn inserted(changes: &[Change]) -> String {
    changes
        .iter()
        .map(|c| match c {
            Change::Insert { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect()
}

#[test]
fn var_tag_action() {
    let ws = workspace();
    let a = action_titles(&ws, CTL, "$post = Post::find()");
    let (title, changes) = a.iter().find(|(t, _)| t.contains("@var")).expect("no @var action");
    assert_eq!(title, "Yii2: add @var \\app\\models\\Post|null $post");
    assert_eq!(inserted(changes), "        /** @var \\app\\models\\Post|null $post */\n");
    let a = action_titles(&ws, CTL, "$mailer = Yii::createObject");
    assert!(a.iter().any(|(t, _)| t == "Yii2: add @var \\app\\components\\Mailer $mailer"), "{a:?}");
    // Already tagged, or not a Yii call: nothing.
    assert!(action_titles(&ws, CTL, "$tagged = Post").iter().all(|(t, _)| !t.contains("@var")));
    assert!(action_titles(&ws, CTL, "$count = Post").iter().all(|(t, _)| !t.contains("@var")));
    assert!(action_titles(&ws, CTL, "$rows = Comment").iter().all(|(t, _)| !t.contains("@var")));
}

#[test]
fn query_class_action() {
    let ws = workspace();
    let a = action_titles(&ws, "models/PostQuery.php", "class PostQuery");
    let (title, changes) = a.iter().find(|(t, _)| t.contains("one()/all()")).expect("no query action");
    assert_eq!(title, "Yii2: add one()/all() return types for Post");
    assert_eq!(
        inserted(changes),
        "/**\n * @method \\app\\models\\Post|null one($db = null)\n * @method \\app\\models\\Post[] all($db = null)\n */\n"
    );
    // An existing docblock gets the missing tag before its end.
    let a = action_titles(&ws, "models/TagQuery.php", "class TagQuery");
    let (_, changes) = a.iter().find(|(t, _)| t.contains("one()/all()")).expect("no query action");
    assert_eq!(inserted(changes), " * @method \\app\\models\\Tag|null one($db = null)\n");
    // Inside the class body: no action.
    assert!(action_titles(&ws, "models/PostQuery.php", "return $this->andWhere")
        .iter()
        .all(|(t, _)| !t.contains("one()/all()")));
    // No model's find() returns CommentQuery: we can't know its model.
    assert!(action_titles(&ws, "models/CommentQuery.php", "class CommentQuery")
        .iter()
        .all(|(t, _)| !t.contains("one()/all()")));
}
